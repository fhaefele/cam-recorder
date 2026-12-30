//! The requests of the browser.
//!
//! | Request | Fields | Answer |
//! | --- | --- | --- |
//! | `GET /` | | The page |
//! | `GET /api/live` | `client`, `session`, `generation`, `seen`, `version`, `independent`, `crop`, `histogram`, `compare`, `status_only` | A [packet](cam_recorder_web::packet) with the newest images or state |
//! | `GET /api/state` | | The state as JSON, for scripts |
//! | `POST /api/display` | `session`, `generation`, `camera`, `settings` | How the images of a camera are shown, for all pages |
//! | `POST /api/bandwidth` | `session`, `generation`, `revision`, `enabled` | JPEG for reduced grayscale views on all pages |
//! | `POST /api/focus` | `session`, `generation`, `revision`, `camera`, `enabled`, `region`, `reset` | One shared region and the new revision |
//! | `POST /api/viewport` | `session`, `generation`, `revision`, `camera`, `mode`, `scale`, `region` | Shared viewport and the new revision |
//!
//! When the state includes a viewport, every POST here requires `client`,
//! `run` and either `lease` or `unclaimed_epoch`. Each Live header includes
//! the viewport used for that answer. Its mode is `fit` (scale 1) or
//! `native` (scale 0.125 through 16). Only native takes a `region`, supplied
//! as `x,y,width,height` in stored pixels. By default Live ignores per-page
//! crops then. A request with `independent=1` uses its own crop and omits the
//! shared viewport from the reply. This grants no control over any settings.
//!
//! # Images
//!
//! With `status_only=1` the page still waits for state changes and receives
//! the final outcome, but withdraws its image request and receives no images.
//!
//! A page asks for images that are newer than those it has, and the answer waits
//! for them, but not longer than half a second. So every page sets its own pace,
//! and never has more than one answer on its way: on a slow connection it gets
//! fewer images, but none that waited in a queue.
//!
//! `client` is a random name of the page. `seen` and `version` are the numbers
//! of the last answer. `crop` is `camera1:x,y,width,height` in sensor pixels of
//! the image that is not turned. That camera is then shown pixel by pixel.
//! `histogram` names a camera for the source histogram and, when there is
//! enough variation, an automatic CLAHE recommendation. `compare` requests a
//! lossless image without peaking for the named camera on this page alone.
//! Only a picture actually shown without peaking carries `compared: true`.
//! When memory is tight, the page still gets the regular image.
//!
//! Send the current `encoding_version` as the bandwidth revision. A different
//! encoding version invalidates older images, even those still being decoded.
//! Native crops and overlays always travel as PNG.
//!
//! Enabling focus takes `x,y,width,height` relative to the stored readout.
//! Omit the region when disabling. Send the revision from the current state
//! and optionally `reset=true` to clear the peak. The reading belongs only
//! to its camera image and inherits its age, even when viewing a crop.
//! When present, `focus.loupe` indexes a lossless PNG of `focus.region`,
//! the native pixels measured at the centre of the selection.
//!
//! Errors have a text for the operator: 422 if the request cannot be fulfilled
//! and 503 if it can be repeated soon.

use crate::{
    board::{Board, Comparison, Crop, End, MAX_CLIENTS, PageState, Refusal, Sent, Wish},
    configuration::{Configuration, Generation},
    handover::Handover,
    image_thread::ImageThread,
    limits::Memory,
    page,
    picture::{Clahe, Region},
    presentation::{Credentials, Edit, Viewport},
};
use cam_recorder_display::Settings as Display;
use cam_recorder_web::{Method, Piece, Query, Request, Response, packet};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// The page takes longer silence for a lost connection.
const LONGEST_WAIT: Duration = Duration::from_millis(500);
const MAX_CLIENT_NAME: usize = 64;

/// Answers the requests of the live page.
pub(crate) struct Routes {
    board: Arc<Board>,
    handover: Arc<Handover>,
    memory: Memory,
    /// Differs between any two sessions, so that no page mixes them up.
    session: String,
    pub(crate) player_id: Option<String>,
    run_directory: String,
}

/// Why a request has no result.
enum Problem {
    Refused(String),
    Busy(String),
}

impl From<&str> for Problem {
    fn from(problem: &str) -> Self {
        Self::Refused(problem.into())
    }
}

type Result<T> = std::result::Result<T, Problem>;

impl Routes {
    pub(crate) fn new(run_directory: &str, images: &ImageThread) -> Self {
        let started = SystemTime::now().duration_since(UNIX_EPOCH);
        let session = format!(
            "{:x}-{:x}",
            std::process::id(),
            started.unwrap_or_default().as_nanos()
        );
        Self {
            board: Arc::clone(&images.board),
            handover: Arc::clone(&images.handover),
            memory: images.memory.clone(),
            run_directory: run_directory.to_owned(),
            session,
            player_id: None,
        }
    }

    pub(crate) fn answer(&self, request: &Request, player: bool) -> Option<Response> {
        type Route = fn(&Routes, &Query) -> Result<Response>;
        let (method, route): (_, Route) = match request.path.as_str() {
            "/api/live" => (Method::Get, Self::live),
            "/api/state" => (Method::Get, Self::state),
            "/api/display" => (Method::Post, Self::display),
            "/api/bandwidth" => (Method::Post, Self::bandwidth),
            "/api/focus" => (Method::Post, Self::focus),
            "/api/viewport" if self.board.shared() => (Method::Post, Self::viewport),
            _ => return page::answer(request, player),
        };
        if request.method != method {
            return Some(Response::error(405, "method not allowed"));
        }
        let result = route(self, &request.query);
        Some(result.unwrap_or_else(|problem| match problem {
            Problem::Refused(problem) => Response::error(422, &problem),
            Problem::Busy(problem) => Response::error(503, &problem),
        }))
    }

    fn live(&self, query: &Query) -> Result<Response> {
        let client = query.get("client").unwrap_or_default();
        if client.is_empty() || client.len() > MAX_CLIENT_NAME {
            return Err("the request does not say which page it comes from".into());
        }
        let number = |name| match query.get(name) {
            Some(text) => text.parse().map_err(|_| "a number is invalid"),
            None => Ok(0),
        };
        let session = query.get("session").unwrap_or_default();
        // Other cameras can have been there then. Only an answer tells the page
        // that this is another session.
        let is_earlier = !session.is_empty() && session != self.session;
        let generation = generation(query)?;
        let independent = query.get("independent") == Some("1");
        let crop = query
            .get("crop")
            .filter(|_| !is_earlier && (independent || !self.board.shared()));
        let crop = self.board.page(|page| {
            crop.filter(|_| generation == page.generation)
                .map(|text| Self::crop(&page.config, text))
                .transpose()
        })?;
        let mut wish = Wish {
            status_only: query.get("status_only") == Some("1"),
            independent,
            seen: number("seen")?,
            version: number("version")?,
            generation,
            crop,
            compare: query
                .get("compare")
                .filter(|_| session == self.session)
                .map(str::parse)
                .transpose()
                .map_err(|_| "unknown camera")?,
        };
        if session != self.session {
            // The page comes from an earlier session or is new.
            (wish.seen, wish.version) = (0, 0);
        }
        let histogram = query.get("histogram").map(str::parse).transpose();
        let histogram = histogram.map_err(|_| "unknown camera")?;

        let visit = self.board.enter(client).map_err(|refusal| {
            Problem::Busy(match refusal {
                Refusal::Full => {
                    format!("{MAX_CLIENTS} pages show the live images already. Close one of them.")
                }
                Refusal::Behind => "the last answer is still on its way".into(),
            })
        })?;
        let update = visit.wait(&wish, LONGEST_WAIT);

        let mut files: Vec<Piece> = Vec::new();
        let mut cameras = Vec::new();
        if let Some((_, frame)) = &update.frame {
            let age = frame.since.elapsed();
            let crop = update
                .crop
                .and_then(|crop| Some((crop.camera, frame.crop(crop)?)));
            // The optional PNG follows the camera files so their indices
            // stay the same whether or not a focus reading is available.
            let mut loupe = None;
            for (&name, whole) in &frame.cameras {
                let sent: &Sent = match crop {
                    Some((camera, sent)) if camera == name => sent,
                    _ => whole,
                };
                let comparison = match &sent.comparison {
                    Comparison::Ready(file) if update.compare == Some(name) => Some(file),
                    _ => None,
                };
                let file: Arc<dyn AsRef<[u8]> + Send + Sync> =
                    Arc::clone(comparison.unwrap_or(&sent.file)) as _;
                files.push(Piece::Shared(file));
                let analysis = whole.analysis.as_ref().filter(|_| histogram == Some(name));
                cameras.push(ImageDocument {
                    name: name.as_str(),
                    image: files.len() - 1,
                    age_ms: age.as_secs_f64() * 1000.0,
                    region: sent.region,
                    step: sent.step,
                    compared: comparison.map(|_| true),
                    histogram: analysis.map(|source| &source.histogram[..]),
                    auto_clahe: analysis.and_then(|source| source.auto_clahe),
                    focus: update
                        .focus
                        .filter(|report| report.camera == name)
                        .map(|report| {
                            let mut reading = report.document();
                            if let Some((region, file)) = &frame.loupe {
                                reading["region"] = json!(region);
                                reading["loupe"] = frame.cameras.len().into();
                                loupe = Some(Piece::Shared(file.clone()));
                            }
                            reading
                        }),
                });
            }
            files.extend(loupe);
        }
        let state = update.page.as_ref().map(|page| self.document(page));
        let header = UpdateDocument {
            session: &self.session,
            generation: update.generation.0.to_string(),
            viewport: update.viewport.map(Viewport::document),
            number: update.frame.as_ref().map(|(number, _)| *number),
            display_version: update
                .frame
                .as_ref()
                .map(|(_, frame)| frame.display_version),
            capture_rate_hz: update
                .frame
                .as_ref()
                .and_then(|(_, frame)| frame.capture_rate_hz),
            waited_ms: update.waited.as_secs_f64() * 1000.0,
            dropped: self.handover.dropped(),
            cameras,
            state,
        };
        let body = packet(&header, files).map_err(|error| Problem::Refused(error.to_string()))?;
        Ok(Response::new("application/octet-stream", body).holding(visit))
    }

    fn state(&self, _: &Query) -> Result<Response> {
        let mut document = self.board.page(|page| self.document(page));
        document["session"] = self.session.as_str().into();
        if let Some(id) = &self.player_id {
            document["player_id"] = id.as_str().into();
        }
        document["clients"] = self.board.clients().into();
        document["max_clients"] = MAX_CLIENTS.into();
        document["dropped"] = self.handover.dropped().into();
        document["image_file_bytes"] = self.memory.used().into();
        Ok(Response::json(&document))
    }

    fn edit<'a>(&self, query: &'a Query, legacy_display: bool) -> Result<Edit<'a>> {
        if query.get("session") != Some(&self.session) {
            return Err("the recorder was started again. Reload the page.".into());
        }
        let shared = self.board.shared();
        if (shared || !legacy_display) && query.get("generation").is_none() {
            return Err("the camera generation is missing".into());
        }
        let credentials = if shared {
            let client = query.get("client").unwrap_or_default();
            let run = query.get("run").unwrap_or_default();
            if client.is_empty() || client.len() > MAX_CLIENT_NAME || run.is_empty() {
                return Err("the page and run must be identified".into());
            }
            Some(Credentials {
                client,
                run,
                lease: query.get("lease"),
                unclaimed_epoch: query.get("unclaimed_epoch"),
            })
        } else {
            None
        };
        Ok(Edit {
            generation: generation(query)?,
            credentials,
        })
    }

    fn display(&self, query: &Query) -> Result<Response> {
        let edit = self.edit(query, true)?;
        let camera = query.get("camera").and_then(|name| name.parse().ok());
        let camera = camera.ok_or("unknown camera")?;
        let text = query.get("settings").ok_or("the request has no settings")?;
        let settings = Display::from_json(text);
        let settings = settings.map_err(|error| Problem::Refused(error.to_string()))?;
        let fields = serde_json::from_str(text).map_err(|_| "invalid display settings")?;
        let change = self.board.set_display(edit, camera, fields, settings)?;
        Ok(Response::json(&change))
    }

    fn bandwidth(&self, query: &Query) -> Result<Response> {
        let edit = self.edit(query, false)?;
        let field = |key| query.get(key).ok_or("incomplete bandwidth request");
        let revision = field("revision")?
            .parse()
            .map_err(|_| "invalid bandwidth revision")?;
        let enabled = field("enabled")?
            .parse()
            .map_err(|_| "invalid bandwidth option")?;
        Ok(Response::json(
            &self.board.set_bandwidth(edit, revision, enabled)?,
        ))
    }

    fn focus(&self, query: &Query) -> Result<Response> {
        let edit = self.edit(query, false)?;
        let field = |key| query.get(key).ok_or("incomplete focus request");
        let revision = field("revision")?
            .parse()
            .map_err(|_| "invalid focus revision")?;
        let camera = field("camera")?.parse().map_err(|_| "unknown camera")?;
        let reset: bool = query
            .get("reset")
            .unwrap_or("false")
            .parse()
            .map_err(|_| "invalid reset")?;
        let region = match (field("enabled")?, query.get("region")) {
            ("true", Some(text)) => Some(region(text).ok_or("a focus region is x,y,width,height")?),
            ("false", None) if !reset => None,
            _ => return Err("a focus region is required only when enabled".into()),
        };
        let (version, selection) = self
            .board
            .set_focus(edit, revision, camera, region, reset)?;
        Ok(Response::json(
            &json!({"version": version, "focus": selection.document()}),
        ))
    }

    fn viewport(&self, query: &Query) -> Result<Response> {
        let edit = self.edit(query, false)?;
        let field = |key| query.get(key).ok_or("incomplete viewport request");
        let requested = Viewport {
            revision: field("revision")?
                .parse()
                .map_err(|_| "invalid viewport revision")?,
            camera: field("camera")?.parse().map_err(|_| "unknown camera")?,
            scale: field("scale")?
                .parse()
                .map_err(|_| "invalid viewport scale")?,
            region: match (field("mode")?, query.get("region")) {
                ("fit", None) => None,
                ("native", Some(text)) => {
                    Some(region(text).ok_or("a viewport region is x,y,width,height")?)
                }
                _ => return Err("only a native viewport needs a region".into()),
            },
        };
        let (version, viewport) = self.board.set_viewport(edit, requested)?;
        Ok(Response::json(
            &json!({"version": version, "viewport": viewport.document()}),
        ))
    }

    fn crop(config: &Configuration, text: &str) -> Result<Crop> {
        let malformed = "a part of an image is camera:x,y,width,height";
        let (camera, numbers) = text.split_once(':').ok_or(malformed)?;
        let region = region(numbers).ok_or(malformed)?;
        let camera = camera.parse().map_err(|_| "unknown camera")?;
        Ok(Crop { camera, region }.checked(config)?)
    }

    /// Everything but the images. The description holds the fixed parts.
    fn document(&self, page: &PageState) -> Value {
        let mut document = page.config.description.clone();
        if let Some(status) = &page.status
            && page.end.is_none()
            && let Some(cameras) = document["cameras"].as_array_mut()
        {
            status.add_timing(page.generation, cameras);
        }
        document["run_directory"] = self.run_directory.as_str().into();
        document["generation"] = page.generation.0.to_string().into();
        document["version"] = page.version.into();
        document["low_bandwidth"] = page.low_bandwidth.into();
        document["encoding_version"] = page.encoding_version.into();
        document["focus"] = page.focus.document();
        if let Some(viewport) = page.viewport {
            document["viewport"] = viewport.document();
        }
        document["status"] = page.status.as_ref().map(|status| status.document()).into();
        let display = page.display.iter();
        document["display"] = display
            .map(|(camera, fields)| (camera.to_string(), fields.clone().into()))
            .collect::<serde_json::Map<_, _>>()
            .into();
        (
            document["failure"],
            document["is_over"],
            document["outcome"],
        ) = match &page.end {
            None => (Value::Null, false.into(), Value::Null),
            Some(End::Failed(problem)) => (problem.as_str().into(), false.into(), Value::Null),
            Some(End::Session(outcome)) => {
                let outcome = outcome.as_ref().map(|outcome| outcome.document());
                (Value::Null, true.into(), outcome.into())
            }
        };
        document
    }
}

#[derive(Serialize)]
struct UpdateDocument<'a> {
    session: &'a str,
    generation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    viewport: Option<Value>,
    /// Of these images. Nothing if there are no new ones.
    number: Option<u64>,
    /// The version of the state whose display settings the images have.
    display_version: Option<u64>,
    /// Camera groups per second, before the preview samples them.
    capture_rate_hz: Option<f64>,
    /// How long the request waited for them.
    waited_ms: f64,
    /// Images that the preview was too slow for.
    dropped: u64,
    cameras: Vec<ImageDocument<'a>>,
    /// Only if the page does not know it yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<Value>,
}

#[derive(Serialize)]
struct ImageDocument<'a> {
    name: &'static str,
    /// The number of its part of the packet.
    image: usize,
    /// When the answer was made.
    age_ms: f64,
    region: Region,
    step: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    compared: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    histogram: Option<&'a [u32]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auto_clahe: Option<Clahe>,
    #[serde(skip_serializing_if = "Option::is_none")]
    focus: Option<Value>,
}

fn region(text: &str) -> Option<Region> {
    let mut numbers = text.split(',');
    let region = Region {
        x: numbers.next()?.parse().ok()?,
        y: numbers.next()?.parse().ok()?,
        width: numbers.next()?.parse().ok()?,
        height: numbers.next()?.parse().ok()?,
    };
    numbers.next().is_none().then_some(region)
}

// Clients of the original protocol know only the first acquisition.
fn generation(query: &Query) -> Result<Generation> {
    match query.get("generation") {
        None => Ok(Generation::INITIAL),
        Some(text) => text
            .parse()
            .map(Generation)
            .map_err(|_| "invalid generation".into()),
    }
}
