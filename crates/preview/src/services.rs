//! The recorder supplies the parts that are available for this run.

use crate::routes::Routes;
use cam_recorder_web::{Request, Response};

type Handler = Box<dyn Fn(&Request) -> Option<Response> + Send + Sync>;

/// Optional parts of the recorder's web server. The default serves Live alone.
#[derive(Default)]
pub struct Services {
    player: Option<Handler>,
    pub(crate) player_id: Option<String>,
    settings: Option<Handler>,
}

impl Services {
    /// Mounts the Player page at /player and its files and API at their usual paths.
    pub fn player(
        mut self,
        id: String,
        page: fn(&Request) -> Response,
        answer: impl Fn(&Request) -> Option<Response> + Send + Sync + 'static,
    ) -> Self {
        self.player_id = Some(id);
        self.player = Some(Box::new(move |request| {
            if request.path == "/player" {
                Some(page(request))
            } else {
                answer(request)
            }
        }));
        self
    }

    /// If only the extra file handle and loading thread would put the
    /// recorder over a limit, keep Live and any settings handler.
    pub(crate) fn fit_player(
        &mut self,
        check: impl Fn(bool) -> Result<(), String>,
    ) -> Result<Option<String>, String> {
        if self.player.is_some() {
            match check(true) {
                Ok(()) => return Ok(None),
                Err(message) => {
                    check(false)?;
                    self.player = None;
                    self.player_id = None;
                    return Ok(Some(format!("Player unavailable: {message}")));
                }
            }
        }
        check(false)?;
        Ok(None)
    }

    pub(crate) fn has_settings(&self) -> bool {
        self.settings.is_some()
    }

    /// The settings panel belongs to Live. Its handler answers only its own requests.
    pub fn settings(
        mut self,
        answer: impl Fn(&Request) -> Option<Response> + Send + Sync + 'static,
    ) -> Self {
        self.settings = Some(Box::new(answer));
        self
    }

    pub(crate) fn answer(&self, live: &Routes, request: &Request) -> Response {
        live.answer(request, self.player.is_some())
            .or_else(|| self.player.as_ref()?(request))
            .or_else(|| self.settings.as_ref()?(request))
            .unwrap_or_else(|| {
                let reason = match request.path.as_str() {
                    "/player" | "/api/collection" | "/api/selection" | "/api/recording"
                    | "/api/publication" | "/api/frame"
                        if self.player.is_none() =>
                    {
                        "Player is unavailable for this run"
                    }
                    path if self.player.is_none() && path.starts_with("/player/") => {
                        "Player is unavailable for this run"
                    }
                    // A mounted handler can still be waiting for tuning startup.
                    "/api/tuning" | "/api/tuning/tuned-session.toml" => {
                        "Settings are unavailable for this run"
                    }
                    _ => "not found",
                };
                Response::error(404, reason)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Preview, Started,
        simulation::{Cameras, settings},
    };
    use cam_recorder_events::PreviewReady;
    use cam_recorder_model::PixelFormat;
    use cam_recorder_playback::{Collection, Player, Sources, page};
    use cam_recorder_web::Method;
    use serde_json::{Value, json};
    use std::time::{Duration, Instant};

    fn live() -> (Started, Routes) {
        let cameras = [(1, 16, 8, 0), (2, 16, 8, 0)];
        let settings = settings(&cameras, PixelFormat::Mono8, 200, "max_width = 16");
        let ready = PreviewReady {
            url: String::new(),
            run_directory: "/run".into(),
            ssh_forwarding: None,
        };
        Preview::start_live(&settings, ready).unwrap()
    }

    fn get(path: &str) -> Request {
        Request {
            method: Method::Get,
            path: path.into(),
            query: Default::default(),
            body: Vec::new(),
        }
    }

    fn text(response: Response) -> String {
        assert_eq!(response.status(), 200);
        String::from_utf8(response.body()).unwrap()
    }

    #[test]
    fn only_available_pages_have_links() {
        let (_started, live) = live();
        let alone = Services::default();
        let home = get("/");
        let html = text(alone.answer(&live, &home));
        assert!(!html.contains("href=\"/player\""));
        let viewer = text(page(&home));
        assert!(viewer.contains(r#"href="/" aria-current="page""#));
        assert!(!viewer.contains("Live</a>"));
        for (path, name) in [
            ("/player", "Player"),
            ("/api/frame", "Player"),
            ("/api/tuning", "Settings"),
            ("/api/tuning/tuned-session.toml", "Settings"),
        ] {
            let response = alone.answer(&live, &get(path));
            assert_eq!(response.status(), 404);
            assert!(String::from_utf8(response.body()).unwrap().contains(name));
        }
    }

    #[test]
    fn only_player_is_left_out_when_the_open_reader_would_exhaust_a_limit() {
        let (_started, live) = live();
        let mut services = Services::default().player("session".into(), page, |_| None);
        let warning = services
            .fit_player(|player| {
                if player {
                    Err("no spare task".into())
                } else {
                    Ok(())
                }
            })
            .unwrap();
        assert_eq!(
            warning.as_deref(),
            Some("Player unavailable: no spare task")
        );
        assert!(services.player_id.is_none());
        assert_eq!(services.answer(&live, &get("/")).status(), 200);
        assert_eq!(services.answer(&live, &get("/player")).status(), 404);
        assert!(
            services
                .fit_player(|_| Err("no free sockets".into()))
                .is_err()
        );
    }

    #[test]
    fn pages_files_and_commands_share_one_router() {
        let (_started, live) = live();
        let collection = Collection::open(Sources {
            watch: true,
            ..Sources::default()
        })
        .unwrap();
        let player = Player::new(collection);
        let together = Services::default()
            .player(player.collection_id().to_owned(), page, move |request| {
                player.answer(request)
            })
            .settings(|request| (request.path == "/api/tuning").then(|| Response::json(&"tuning")));
        let answer = |path| together.answer(&live, &get(path));
        assert!(text(answer("/")).contains(r#"href="/player" target="_blank" rel="noopener""#));
        let html = text(answer("/player"));
        assert!(html.contains(r#"href="/player" aria-current="page""#));
        assert!(html.contains(r#"href="/""#));
        for path in [
            "/shared/view.js",
            "/live/main.js",
            "/player/main.js",
            "/api/collection",
            "/api/state",
        ] {
            assert_eq!(answer(path).status(), 200, "{path}");
            let post = Request {
                method: Method::Post,
                ..get(path)
            };
            assert_eq!(together.answer(&live, &post).status(), 405, "{path}");
        }
        assert_eq!(text(answer("/api/tuning")), "\"tuning\"");
        assert_eq!(answer("/api/selection").status(), 405);
        assert_eq!(answer("/unknown").status(), 404);
    }

    fn header(response: &Response) -> Value {
        assert_eq!(response.status(), 200);
        let body = response.body();
        let (length, rest) = body.split_first_chunk().unwrap();
        serde_json::from_slice(&rest[..u32::from_be_bytes(*length) as usize]).unwrap()
    }

    #[test]
    fn one_session_replaces_its_cameras_and_shows_only_new_pixels() {
        let (mut started, live) = live();
        let services = Services::default();
        let answer = |request| services.answer(&live, &request);
        let state = || serde_json::from_slice::<Value>(&answer(get("/api/state")).body()).unwrap();
        let first = state();
        let session = first["session"].as_str().unwrap();
        let display = |generation| Request {
            method: Method::Post,
            query: [
                ("session", session),
                ("generation", generation),
                ("camera", "camera1"),
                ("settings", r#"{"edges":true}"#),
            ]
            .into_iter()
            .collect(),
            ..get("/api/display")
        };
        assert_eq!(answer(display("1")).status(), 200);
        let ask = |generation, crop| {
            answer(Request {
                query: [
                    ("session", session),
                    ("client", "live"),
                    ("generation", generation),
                    ("crop", crop),
                    ("histogram", "camera1"),
                ]
                .into_iter()
                .collect(),
                ..get("/api/live")
            })
        };
        let old = "camera2:0,0,16,8";
        assert_eq!(header(&ask("1", old))["generation"], "1");
        let cameras = [(1, 48, 24, 90), (3, 32, 16, 180), (4, 64, 32, 270)];
        let settings = settings(&cameras, PixelFormat::Mono12, 100, "");
        let next = started.preview.replace(&settings);
        let second = state();
        assert_eq!(second["session"], session);
        assert_eq!(second["generation"], "2");
        assert_eq!(second["display"], json!({}));
        assert_eq!(second["frame_rate_hz"], 100.0);
        assert_eq!(second["cameras"].as_array().unwrap().len(), 3);
        for (index, (id, width, height, turn)) in cameras.into_iter().enumerate() {
            let camera = &second["cameras"][index];
            assert_eq!(camera["name"], format!("camera{id}"));
            assert_eq!(camera["width"], width);
            assert_eq!(camera["height"], height);
            assert_eq!(camera["turn_clockwise"], turn);
            assert_eq!(camera["pixel_format"], "Mono12");
        }
        let reset = header(&ask("1", old));
        assert_eq!(reset["state"]["cameras"], second["cameras"]);
        assert_eq!(reset["generation"], "2");
        assert_eq!(reset["parts"], json!([]));
        assert_eq!(ask("2", old).status(), 422);
        assert_eq!(answer(display("1")).status(), 422);
        let source = Cameras::new(&settings, 1);
        let images = source.group(|_, x, _| (x as u16) << 4).unwrap();
        let end = Instant::now() + Duration::from_secs(10);
        let copied = Instant::now() - Duration::from_secs(2);
        let response = loop {
            started.feed.offer_for(next, &images, copied);
            let response = ask("2", "camera1:30,0,10,8");
            if header(&response)["number"].is_number() {
                break response;
            }
            assert!(Instant::now() < end, "no images: {}", state());
            std::thread::sleep(Duration::from_millis(1));
        };
        let images = header(&response);
        assert_eq!(images["generation"], "2");
        assert!(images["cameras"][0]["age_ms"].as_f64().unwrap() >= 2000.0);
        assert_eq!(images["cameras"][0]["histogram"][3], 8);
        assert_eq!(images["cameras"][0]["region"]["x"], 30);
        assert_eq!(images["cameras"][1]["step"], 2);
        // A slow reader keeps its place and its files count across replacements.
        started.preview.replace(&settings);
        assert_eq!(ask("2", old).status(), 503);
        assert!(state()["image_file_bytes"].as_u64().unwrap() > 0);
        drop(response);
        assert_eq!(state()["image_file_bytes"], 0);
    }
}
