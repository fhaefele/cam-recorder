//! The requests of the browser.
//!
//! | Request | Fields | Answer |
//! | --- | --- | --- |
//! | `GET /api/collection` | | The list of recordings |
//! | `GET /api/publication` | `collection_id`, `recording_id` | Late invalidation, only while recording |
//! | `POST /api/selection` | `id` | Like `/api/recording`, for all browsers from now on |
//! | `GET /api/recording` | `recording_id` | Cameras and positions, or `null` if nothing is selected |
//! | `GET /api/frame` | `recording_id`, `position`, `alignment`, `settings`, `reduction` | A [packet](cam_recorder_web::packet) with one PNG file per image |
//!
//! `/player/…` are the files of the [page](crate::page).
//!
//! Every other request can name the `collection_id` that it is about,
//! and `/api/frame` must. Errors have a text for the operator: 422 if the
//! request cannot be fulfilled and 503 if it can be repeated soon.

use crate::{
    Publications,
    alignment::Cell,
    clip::{Clip, ClipCamera, Order, Positions},
    collection::{Collection, EntryState, RecordingId},
    labels::labels,
    page,
    render::{self, Turns},
};
use cam_recorder_display::{Reduction, Settings};
use cam_recorder_web::{Method, Query, Request, Response, packet};
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::Arc;

/// Answers the requests of the page that plays recordings.
pub struct Player {
    collection: Collection,
    turns: Arc<Turns>,
}

/// Why a request has no result.
enum Problem {
    Refused(String),
    Busy,
}

impl From<String> for Problem {
    fn from(problem: String) -> Self {
        Self::Refused(problem)
    }
}

impl From<&str> for Problem {
    fn from(problem: &str) -> Self {
        Self::Refused(problem.into())
    }
}

type Result<T> = std::result::Result<T, Problem>;

impl Player {
    pub fn new(collection: Collection) -> Self {
        Self {
            collection,
            turns: Arc::default(),
        }
    }

    /// An initially empty Player for the recorder's low-priority web server.
    /// No directory watcher, render threads or log reads are needed.
    pub fn embedded() -> (Self, Publications) {
        let feed = Publications::new();
        let collection = Collection::published(feed.run());
        (Self::new(collection), feed)
    }

    /// Binds the recorder's status and the Player to the same run.
    pub fn collection_id(&self) -> &str {
        self.collection.id()
    }

    /// Nothing if the path does not belong to the Player.
    pub fn answer(&self, request: &Request) -> Option<Response> {
        type Route = fn(&Player, &Query) -> Result<Response>;
        let (method, route): (_, Route) = match request.path.as_str() {
            "/api/collection" => (Method::Get, Self::list),
            "/api/publication" if self.collection.run().is_some() => {
                (Method::Get, Self::publication)
            }
            "/api/selection" => (Method::Post, Self::select),
            "/api/recording" => (Method::Get, Self::recording),
            "/api/frame" => (Method::Get, Self::frame),
            _ => return page::file_of_page(request),
        };
        if request.method != method {
            return Some(Response::error(405, "method not allowed"));
        }
        let visit = if let Some(run) = self.collection.run()
            && request.path != "/api/publication"
        {
            let Some(visit) = run.enter() else {
                return Some(Response::error(503, "the Player is busy"));
            };
            let empty = request.path == "/api/recording"
                && request.query.get("recording_id").is_none()
                && self.collection.selected().is_none();
            if !empty && request.path != "/api/collection" && run.paused() {
                return Some(Response::error(503, "playback is paused while recording"));
            }
            Some(visit)
        } else {
            None
        };
        let response = route(self, &request.query).unwrap_or_else(|problem| match problem {
            Problem::Refused(problem) => Response::error(422, &problem),
            Problem::Busy => Response::error(503, "the viewer is busy"),
        });
        Some(match visit {
            Some(visit) => response.holding(visit),
            None => response,
        })
    }

    fn list(&self, query: &Query) -> Result<Response> {
        self.check_collection(query)?;
        let overview = self.collection.overview();
        let labels = labels(overview.recordings.iter().map(|listed| &*listed.path));
        let entries: Vec<_> = overview
            .recordings
            .iter()
            .map(|listed| {
                let (state, error) = match &listed.state {
                    EntryState::Pending => ("pending", None),
                    EntryState::Ready => ("ready", None),
                    EntryState::Failed(problem) => ("failed", Some(problem.as_str())),
                    EntryState::Gone => ("gone", Some("the file was deleted, moved or replaced")),
                };
                json!({
                    "id": listed.id.0.to_string(),
                    "path": listed.path.to_string_lossy(),
                    "label": labels[&*listed.path],
                    "state": state,
                    "error": error,
                })
            })
            .collect();
        Ok(Response::json(&json!({
            "collection_id": self.collection.id(),
            "entries": entries,
            "watch": self.collection.watch(),
            "omitted_failures": overview.omitted_failures,
            "directory_error": overview.directory_problem,
        })))
    }

    fn publication(&self, query: &Query) -> Result<Response> {
        self.check_collection(query)?;
        let run = self.collection.run().ok_or("no recording session")?;
        let id = recording_id(query, "recording_id")?.ok_or("the request names no recording")?;
        if query.get("collection_id").is_none() {
            return Err("the request names no collection".into());
        }
        Ok(Response::json(&json!({
            "collection_id": self.collection.id(),
            "recording_id": id.0.to_string(),
            "invalidation": run.invalidation(id)?,
        })))
    }

    fn select(&self, query: &Query) -> Result<Response> {
        self.check_collection(query)?;
        let id = recording_id(query, "id")?.ok_or("the request names no recording")?;
        let clip = self.collection.select(id)?;
        Ok(self.describe(id, &clip))
    }

    fn recording(&self, query: &Query) -> Result<Response> {
        self.check_collection(query)?;
        let requested = recording_id(query, "recording_id")?;
        let Some(id) = requested.or_else(|| self.collection.selected()) else {
            return Ok(Response::json(&Value::Null));
        };
        match self.collection.clip_with_log(id) {
            Ok(clip) => Ok(self.describe(id, &clip)),
            // Opening it can discover an overwrite and clear the selection.
            Err(_) if requested.is_none() && self.collection.selected().is_none() => {
                Ok(Response::json(&Value::Null))
            }
            Err(problem) => Err(problem.into()),
        }
    }

    fn frame(&self, query: &Query) -> Result<Response> {
        if query.get("collection_id").is_none() {
            return Err("the request names no collection".into());
        }
        self.check_collection(query)?;
        let id = recording_id(query, "recording_id")?;
        let id = id.ok_or("the request names no recording")?;
        let position = query.get("position").and_then(|text| text.parse().ok());
        let position: u64 = position.ok_or("frame position outside recording")?;
        let order = query.get("alignment").and_then(Order::from_name);
        let order = order.ok_or("unknown playback alignment")?;
        let settings = query.get("settings").map(Settings::from_json);
        let settings = settings.transpose().map_err(|error| error.to_string())?;
        let settings = settings.unwrap_or_default();

        let clip = self.collection.clip(id)?;
        let positions = clip.positions(order)?;
        let cells: Option<Vec<_>> = (0..clip.cameras().len())
            .map(|camera| positions.cell(camera, position))
            .collect();
        let cells = cells.ok_or("frame position outside recording")?;
        let reductions = reductions(query.get("reduction"), cells.len())?;
        let run = self.collection.run().map(AsRef::as_ref);
        let turn = if run.is_none() {
            Some(
                self.turns
                    .take(render::needed_bytes(clip.sizes(), &settings))
                    .ok_or(Problem::Busy)?,
            )
        } else {
            None
        };
        // The images can be drawn, so they may close another recording.
        self.collection.keep_open(id, &clip);
        let render = |clip: &Clip| {
            render::images(clip, &cells, &settings, &reductions, run).ok_or(Problem::Busy)
        };
        let mut images = render(&clip)?;
        if images.iter().any(|image| image.is_err()) && !clip.is_untouched() {
            // It fails with the reason if this was more than a new name.
            let again = self.collection.clip(id)?;
            images = render(&again)?;
        }

        let mut files = Vec::new();
        let cameras: Vec<_> = clip
            .cameras()
            .iter()
            .zip(cells.iter().zip(images))
            .map(|(camera, (cell, image))| {
                let (state, image, error) = match (cell, image) {
                    (_, Err(problem)) => ("unreadable", None, Some(problem)),
                    (Cell::Image(_), Ok(image)) => ("image", image, None),
                    (Cell::Missing, _) => ("missing", None, None),
                    (Cell::Uncertain, _) => ("uncertain", None, None),
                };
                let part = image.map(|image| {
                    files.push(image);
                    files.len() - 1
                });
                json!({ "name": camera.name, "state": state, "image": part, "error": error })
            })
            .collect();
        let header = json!({
            "collection_id": self.collection.id(),
            "recording_id": id.0.to_string(),
            "alignment": order.name(),
            "position": position,
            "trigger_relative": trigger_relative(positions, position),
            "cameras": cameras,
        });
        let body = packet(&header, files).map_err(|error| error.to_string())?;
        let response = Response::new("application/octet-stream", body);
        Ok(match turn {
            Some(turn) => response.holding(turn),
            None => response,
        })
    }

    /// A page of an earlier program must not show recordings of this one.
    fn check_collection(&self, query: &Query) -> Result<()> {
        match query.get("collection_id") {
            Some(id) if id != self.collection.id() => {
                if self.collection.run().is_some() {
                    Err("Recorder restarted. Reload the Player.".into())
                } else {
                    Err("the viewer was started again; choose a recording from the list".into())
                }
            }
            _ => Ok(()),
        }
    }

    fn describe(&self, id: RecordingId, clip: &Clip) -> Response {
        let contents = clip.contents();
        let cameras = clip.cameras().iter().zip(&contents.cameras);
        let invalidation = match self.collection.run().map(|run| run.invalidation(id)) {
            Some(Ok(value)) => value,
            Some(Err(message)) => return Response::error(422, message),
            None => None,
        };
        Response::json(&RecordingDocument {
            collection_id: self.collection.id(),
            recording_id: id.0.to_string(),
            label: self.collection.label(id),
            configured_rate_hz: contents.configuration.frame_rate(),
            valid: if invalidation.is_some() {
                Some(false)
            } else {
                contents.valid()
            },
            invalidation,
            unfinished: clip.is_unfinished(),
            losses: contents.losses.as_deref(),
            problems: clip.problems(),
            cameras: cameras
                .map(|(shown, stored)| CameraDocument::new(shown, stored))
                .collect(),
            alignment: clip.usual_order().map(Order::name),
            timestamps: PositionsDocument::new(clip.positions(Order::Timestamps)),
            recorded: PositionsDocument::new(clip.positions(Order::Recorded)),
        })
    }
}

/// Saturates only for numbers that no recording has.
fn trigger_relative(positions: &Positions, position: u64) -> Option<i64> {
    let first = positions.first_trigger_relative()?;
    Some(first.saturating_add_unsigned(position))
}

fn recording_id(query: &Query, name: &str) -> Result<Option<RecordingId>> {
    let id = query.get(name).map(str::parse);
    let id = id.transpose().map_err(|_| "unknown recording selection")?;
    Ok(id.map(RecordingId))
}

/// `1`, `2` or `4` for each camera, separated by commas. Without them all images
/// have their full size.
fn reductions(list: Option<&str>, cameras: usize) -> Result<Vec<Reduction>> {
    let Some(list) = list else {
        return Ok(vec![Reduction::None; cameras]);
    };
    let known = list.split(',').map(|factor| match factor {
        "1" => Some(Reduction::None),
        "2" => Some(Reduction::Half),
        "4" => Some(Reduction::Quarter),
        _ => None,
    });
    let known: Option<Vec<_>> = known.collect();
    let known = known.filter(|known| known.len() == cameras);
    known.ok_or("the request needs a known reduction for each camera".into())
}

/// Written without [`serde_json::Value`], which cannot hold every number that a
/// file can.
#[derive(Serialize)]
struct RecordingDocument<'a> {
    collection_id: &'a str,
    recording_id: String,
    /// The name with its directory if there are several of this name.
    label: Option<String>,
    configured_rate_hz: Option<f64>,
    valid: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    invalidation: Option<String>,
    unfinished: bool,
    losses: Option<&'a [String]>,
    /// Contradictions in the file.
    problems: Vec<String>,
    cameras: Vec<CameraDocument<'a>>,
    /// What to show unless somebody asks for something else.
    alignment: Option<&'static str>,
    timestamps: PositionsDocument<'a>,
    recorded: PositionsDocument<'a>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum PositionsDocument<'a> {
    Known {
        position_count: u64,
        first_trigger_relative: Option<i64>,
    },
    Unknown {
        error: &'a str,
    },
}

impl<'a> PositionsDocument<'a> {
    fn new(positions: std::result::Result<&Positions, &'a str>) -> Self {
        match positions {
            Ok(positions) => Self::Known {
                position_count: positions.count(),
                first_trigger_relative: positions.first_trigger_relative(),
            },
            Err(error) => Self::Unknown { error },
        }
    }
}

#[derive(Serialize)]
struct CameraDocument<'a> {
    name: &'a str,
    hardware_id: Option<&'a str>,
    /// Of the stored image.
    width: u64,
    height: u64,
    /// How far the image has to be turned clockwise to be upright.
    turn_clockwise: u16,
    pixel_format: &'static str,
    settings: Option<&'a cam_recorder_recording::Attributes>,
    timing: Option<&'a cam_recorder_recording::Attributes>,
}

impl<'a> CameraDocument<'a> {
    fn new(shown: &'a ClipCamera, stored: &'a cam_recorder_recording::Camera) -> Self {
        Self {
            name: &shown.name,
            hardware_id: stored.hardware_id.as_deref(),
            width: shown.width,
            height: shown.height,
            // The stored image is turned this far counter-clockwise.
            turn_clockwise: shown.orientation.degrees(),
            pixel_format: shown.format.name(),
            settings: stored.settings.as_ref(),
            timing: stored.timing.as_ref(),
        }
    }
}
