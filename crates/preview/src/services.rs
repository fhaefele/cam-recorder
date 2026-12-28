//! The recorder supplies the parts that are available for this run.

use crate::routes::Routes;
use cam_recorder_web::{Request, Response};

pub(crate) type Presentation = dyn Fn(&str, &str, Option<&str>, Option<&str>) -> bool + Send + Sync;

type Handler = Box<dyn Fn(&Request) -> Option<Response> + Send + Sync>;

/// Optional parts of the recorder's web server. The default serves Live alone.
#[derive(Default)]
pub struct Services {
    player: Option<Handler>,
    pub(crate) player_id: Option<String>,
    settings: Option<Handler>,
    pub(crate) presentation: Option<Box<Presentation>>,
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

    /// Share the Live viewport across pages. Check every presentation edit
    /// against the current controller, using the client, run, lease and
    /// unclaimed epoch. Exactly one of the last two is present.
    ///
    /// The check runs under the preview board lock. It must not block or
    /// call back into the preview.
    pub fn presentation(
        mut self,
        allow: impl Fn(&str, &str, Option<&str>, Option<&str>) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.presentation = Some(Box::new(allow));
        self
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
        live_with(None)
    }

    fn live_with(presentation: Option<Box<Presentation>>) -> (Started, Routes) {
        let cameras = [(1, 16, 8, 0), (2, 16, 8, 0)];
        let settings = settings(&cameras, PixelFormat::Mono8, 200, "max_width = 16");
        let ready = PreviewReady {
            url: String::new(),
            run_directory: "/run".into(),
            ssh_forwarding: None,
        };
        Preview::start_live(&settings, ready, presentation).unwrap()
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

    fn controlled() -> (Services, Started, Routes) {
        let mut services = Services::default().presentation(|client, run, lease, epoch| {
            run == "run"
                && ((client == "owner" && lease == Some("current"))
                    || (client == "visitor" && epoch == Some("7")))
        });
        let (started, live) = live_with(services.presentation.take());
        (services, started, live)
    }

    fn state(services: &Services, live: &Routes) -> Value {
        let response = services.answer(live, &get("/api/state"));
        serde_json::from_slice(&response.body()).unwrap()
    }

    #[test]
    fn a_missing_controller_does_not_authorize_standalone_edits() {
        let services = Services::default();
        let (mut started, live) = live_with(Some(Box::new(|_, _, _, _| false)));
        let first = state(&services, &live);
        assert!(first["viewport"].is_object());
        let fields = [
            ("session", first["session"].as_str().unwrap()),
            ("generation", "1"),
            ("camera", "camera1"),
            ("settings", r#"{"edges":true}"#),
        ];
        let display = |proof: &[(&str, &str)]| {
            let request = Request {
                method: Method::Post,
                query: fields.iter().chain(proof).copied().collect(),
                ..get("/api/display")
            };
            services.answer(&live, &request).status()
        };
        let stale = [
            ("client", "visitor"),
            ("run", "run"),
            ("unclaimed_epoch", "7"),
        ];
        assert_eq!(display(&stale), 422);
        assert_eq!(display(&[]), 422);
        assert_eq!(state(&services, &live), first);

        // A tab can already have seen the pending viewport. Its next poll
        // must release the follower controls even without any camera images.
        started.preview.without_presentation();
        let request = Request {
            query: [
                ("session", first["session"].as_str().unwrap()),
                ("client", "visitor"),
                ("generation", "1"),
                ("version", "1"),
            ]
            .into_iter()
            .collect(),
            ..get("/api/live")
        };
        let packet = header(&services.answer(&live, &request));
        assert_eq!(packet["state"]["version"], 2);
        assert!(packet["state"].get("viewport").is_none());
        assert!(packet["viewport"].is_null());
        assert_eq!(services.answer(&live, &get("/api/viewport")).status(), 404);
        assert_eq!(display(&[]), 200);
        started.preview.restart();
        assert!(state(&services, &live).get("viewport").is_none());
        assert_eq!(display(&[]), 422);
    }

    #[test]
    fn presentation_requires_current_authority_for_all_four_edits() {
        let (services, _started, live) = controlled();
        let initial = state(&services, &live);
        let session = initial["session"].as_str().unwrap();
        let owner = [("client", "owner"), ("run", "run"), ("lease", "current")];
        let visitor = [
            ("client", "visitor"),
            ("run", "run"),
            ("unclaimed_epoch", "7"),
        ];
        let identity = [("generation", "1"), ("session", session)];
        for (path, fields) in [
            (
                "/api/display",
                vec![("camera", "camera1"), ("settings", r#"{"edges":true}"#)],
            ),
            (
                "/api/bandwidth",
                vec![("revision", "1"), ("enabled", "true")],
            ),
            (
                "/api/focus",
                vec![
                    ("revision", "0"),
                    ("camera", "camera1"),
                    ("enabled", "true"),
                    ("region", "0,0,16,8"),
                    ("reset", "true"),
                ],
            ),
            (
                "/api/viewport",
                vec![
                    ("revision", "1"),
                    ("camera", "camera2"),
                    ("mode", "fit"),
                    ("scale", "1"),
                ],
            ),
        ] {
            let post = |target: &[(&str, &str)], credentials: &[(&str, &str)]| {
                let request = Request {
                    method: Method::Post,
                    query: fields
                        .iter()
                        .chain(target)
                        .chain(credentials)
                        .copied()
                        .collect(),
                    ..get(path)
                };
                services.answer(&live, &request).status()
            };
            let before = state(&services, &live);
            assert_eq!(post(&identity[1..], &owner), 422, "{path}");
            assert_eq!(post(&identity[..1], &owner), 422, "{path}");
            assert_eq!(
                post(&[("generation", "2"), ("session", session)], &owner),
                422,
                "{path}"
            );
            assert_eq!(post(&identity, &owner[..2]), 422, "{path}");
            let mut denied = owner;
            denied[2].1 = "stale";
            assert_eq!(post(&identity, &denied), 422, "{path}");
            assert_eq!(
                post(&identity, &[owner[0], owner[1], owner[2], visitor[2]]),
                422,
                "{path}"
            );
            assert_eq!(state(&services, &live), before, "{path}");
            let allowed = if path == "/api/focus" {
                &visitor
            } else {
                &owner
            };
            assert_eq!(post(&identity, allowed), 200, "{path}");
        }
    }

    #[test]
    fn viewport_follows_the_selected_stored_pixels_across_pages_until_restart() {
        let (services, mut started, live) = controlled();
        let first = state(&services, &live);
        let session = first["session"].as_str().unwrap();
        let initial =
            json!({"revision":1, "camera":"camera1", "mode":"fit", "scale":1.0, "region":null});
        assert_eq!(first["viewport"], initial);
        let post = |scale, region| {
            let request = Request {
                method: Method::Post,
                query: [
                    ("session", session),
                    ("generation", "1"),
                    ("client", "owner"),
                    ("run", "run"),
                    ("lease", "current"),
                    ("revision", "1"),
                    ("camera", "camera2"),
                    ("mode", "native"),
                    ("scale", scale),
                    ("region", region),
                ]
                .into_iter()
                .collect(),
                ..get("/api/viewport")
            };
            services.answer(&live, &request)
        };
        let crop = "4,2,8,4";
        for scale in ["0", "0.124", "17", "NaN", "inf"] {
            assert_eq!(post(scale, crop).status(), 422);
        }
        assert_eq!(post("1", "4,2,13,4").status(), 422);
        let answer: Value = serde_json::from_str(&text(post("0.125", crop))).unwrap();
        let selected = json!({"revision":2,"camera":"camera2","mode":"native","scale":0.125,
            "region":{"x":4,"y":2,"width":8,"height":4}});
        assert_eq!(answer["viewport"], selected);
        assert_eq!(post("1", crop).status(), 422);
        let current = state(&services, &live);
        assert_eq!(current["viewport"], selected);
        assert_eq!(current["version"], answer["version"]);

        let cameras = [(1, 16, 8, 0), (2, 16, 8, 0)];
        let settings = settings(&cameras, PixelFormat::Mono8, 200, "max_width = 16");
        let source = Cameras::new(&settings, 1);
        let group = source.group(|_, x, _| x as u16).unwrap();
        for (client, wish) in [("owner", "camera1:0,0,4,4"), ("reader", "invalid")] {
            let request = Request {
                query: [
                    ("session", session),
                    ("generation", "1"),
                    ("client", client),
                    ("crop", wish),
                ]
                .into_iter()
                .collect(),
                ..get("/api/live")
            };
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                started.feed.offer(&group);
                let packet = header(&services.answer(&live, &request));
                assert_eq!(packet["viewport"], selected);
                assert_eq!(packet["state"]["viewport"], selected);
                if packet["number"].is_number() {
                    assert_eq!(packet["cameras"][0]["region"]["width"], 16);
                    assert_eq!(packet["cameras"][1]["region"], selected["region"]);
                    assert_eq!(packet["cameras"][1]["step"], 1);
                    break;
                }
                assert!(Instant::now() < deadline, "missing images: {packet}");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        started.preview.restart();
        assert_eq!(post("2", crop).status(), 422);
        // Full-sensor preview and restoration both replace the acquisition.
        // Retain the selected camera, but never reuse the old crop.
        let mut restored = initial;
        restored["camera"] = "camera2".into();
        assert_eq!(state(&services, &live)["viewport"], restored);
    }

    #[test]
    fn one_session_replaces_its_cameras_and_shows_only_new_pixels() {
        let (mut started, live) = live();
        let services = Services::default();
        let answer = |request| services.answer(&live, &request);
        let state = || serde_json::from_slice::<Value>(&answer(get("/api/state")).body()).unwrap();
        let first = state();
        assert!(first.get("viewport").is_none());
        assert_eq!(answer(get("/api/viewport")).status(), 404);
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
