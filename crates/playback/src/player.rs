//! The requests of the browser.
//!
//! | Request | Fields | Answer |
//! | --- | --- | --- |
//! | `GET /api/workspace` | | What this server offers |
//! | `GET /api/collection` | | The list of recordings |
//! | `POST /api/selection` | `id` | Like `/api/recording`, for all browsers from now on |
//! | `GET /api/recording` | `recording_id` | Cameras and positions, or `null` if nothing is selected |
//! | `GET /api/frame` | `recording_id`, `position`, `alignment`, `settings`, `reduction` | A [packet](cam_recorder_web::packet) with one PNG file per image |
//!
//! `/player/…` are the files of the [page](crate::page).
//!
//! Every request except the first can name the `collection_id` that it is about,
//! and `/api/frame` must. Errors have a text for the operator: 422 if the
//! request cannot be fulfilled and 503 if it can be repeated soon.

use crate::{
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

    /// Nothing if the path does not belong to the Player.
    pub fn answer(&self, request: &Request) -> Option<Response> {
        type Route = fn(&Player, &Query) -> Result<Response>;
        let (method, route): (_, Route) = match request.path.as_str() {
            "/api/workspace" => (Method::Get, Self::workspace),
            "/api/collection" => (Method::Get, Self::list),
            "/api/selection" => (Method::Post, Self::select),
            "/api/recording" => (Method::Get, Self::recording),
            "/api/frame" => (Method::Get, Self::frame),
            _ => return page::file_of_page(request),
        };
        if request.method != method {
            return Some(Response::error(405, "method not allowed"));
        }
        let result = route(self, &request.query);
        Some(result.unwrap_or_else(|problem| match problem {
            Problem::Refused(problem) => Response::error(422, &problem),
            Problem::Busy => Response::error(503, "the viewer is busy"),
        }))
    }

    fn workspace(&self, _: &Query) -> Result<Response> {
        Ok(Response::json(&json!({ "live": false, "player": true })))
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
                    EntryState::Gone => ("gone", Some("the file was deleted or replaced")),
                };
                json!({
                    "id": listed.id.0.to_string(),
                    "path": listed.path.to_string_lossy(),
                    "filename": listed.path.file_name().unwrap_or_default().to_string_lossy(),
                    "label": labels[&*listed.path],
                    "state": state,
                    "error": error,
                })
            })
            .collect();
        Ok(Response::json(&json!({
            "collection_id": self.collection.id(),
            "entries": entries,
            "selected_id": overview.selected.map(|id| id.0.to_string()),
            "watch": self.collection.watch(),
            "omitted_failures": overview.omitted_failures,
            "directory_error": overview.directory_problem,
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
        let id = match recording_id(query, "recording_id")? {
            Some(id) => id,
            None => match self.collection.selected() {
                Some(id) => id,
                None => return Ok(Response::json(&Value::Null)),
            },
        };
        let clip = self.collection.clip_with_log(id)?;
        Ok(self.describe(id, &clip))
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

        let turn = self.turns.take().ok_or(Problem::Busy)?;
        let clip = self.collection.clip(id)?;
        let positions = clip.positions(order)?;
        let cells: Option<Vec<_>> = (0..clip.cameras().len())
            .map(|camera| positions.cell(camera, position))
            .collect();
        let cells = cells.ok_or("frame position outside recording")?;
        let reductions = reductions(query.get("reduction"), cells.len())?;
        let images = render::images(&clip, &cells, &settings.unwrap_or_default(), &reductions)
            .map_err(|problem| format!("corrupt or unreadable frame: {problem}"))?;

        let mut files = Vec::new();
        let cameras: Vec<_> = clip
            .cameras()
            .iter()
            .zip(cells.iter().zip(images))
            .map(|(camera, (cell, image))| {
                let part = image.map(|image| {
                    files.push(image);
                    files.len() - 1
                });
                let (state, number) = match cell {
                    Cell::Image(number) => ("image", Some(number)),
                    Cell::Missing => ("missing", None),
                    Cell::Uncertain => ("uncertain", None),
                };
                json!({
                    "name": camera.name,
                    "state": state,
                    "image": part,
                    "image_number": number,
                })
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
        Ok(Response::new("application/octet-stream", body).holding(turn))
    }

    /// A page of an earlier program must not show recordings of this one.
    fn check_collection(&self, query: &Query) -> Result<()> {
        match query.get("collection_id") {
            Some(id) if id != self.collection.id() => {
                Err("recording collection changed; reload the Player".into())
            }
            _ => Ok(()),
        }
    }

    fn describe(&self, id: RecordingId, clip: &Clip) -> Response {
        let contents = clip.contents();
        let cameras = clip.cameras().iter().zip(&contents.cameras);
        Response::json(&RecordingDocument {
            collection_id: self.collection.id(),
            recording_id: id.0.to_string(),
            filename: self.collection.file_name(id),
            label: self.collection.label(id),
            configured_rate_hz: contents.configuration.frame_rate(),
            valid: contents.valid(),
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
    filename: Option<String>,
    /// The name with its directory if there are several of this name.
    label: Option<String>,
    configured_rate_hz: Option<f64>,
    valid: Option<bool>,
    losses: Option<&'a [String]>,
    /// Contradictions in the file that do not concern its images.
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
    bit_depth: u32,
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
            bit_depth: shown.format.significant_bits(),
            settings: stored.settings.as_ref(),
            timing: stored.timing.as_ref(),
        }
    }
}
