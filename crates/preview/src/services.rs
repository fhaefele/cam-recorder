//! The recorder supplies the parts that are available for this run.

use crate::routes::Routes;
use cam_recorder_web::{Request, Response};

type Handler = Box<dyn Fn(&Request) -> Option<Response> + Send + Sync>;

/// Optional parts of the recorder's web server. The default serves Live alone.
#[derive(Default)]
pub struct Services {
    player: Option<Handler>,
    settings: Option<Handler>,
}

impl Services {
    /// Mounts the Player page at /player and its files and API at their usual paths.
    pub fn player(
        mut self,
        page: fn(&Request) -> Response,
        answer: impl Fn(&Request) -> Option<Response> + Send + Sync + 'static,
    ) -> Self {
        self.player = Some(Box::new(move |request| {
            if request.path == "/player" {
                Some(page(request))
            } else {
                answer(request)
            }
        }));
        self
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
                    | "/api/frame"
                        if self.player.is_none() =>
                    {
                        "Player is unavailable for this run"
                    }
                    path if self.player.is_none() && path.starts_with("/player/") => {
                        "Player is unavailable for this run"
                    }
                    "/api/tuning" | "/api/tuning/export" if self.settings.is_none() => {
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
    use crate::{board::Board, handover, image_thread::ImageThread, simulation, status};
    use cam_recorder_model::PixelFormat;
    use cam_recorder_playback::{Collection, Player, Sources, page};
    use cam_recorder_web::Method;
    use std::{sync::Arc, time::Duration};

    fn live() -> Routes {
        let cameras = [(1, 16, 8, 0), (2, 16, 8, 0)];
        let settings = simulation::settings(&cameras, PixelFormat::Mono8, 200, "");
        let board = Arc::new(Board::new(status::channel().1));
        let images = ImageThread::new(&settings, board, handover::channel(Duration::ZERO).1);
        Routes::new(&settings, "/run".as_ref(), &images)
    }

    fn get(path: &str) -> Request {
        Request {
            method: Method::Get,
            path: path.into(),
            query: Default::default(),
        }
    }

    fn text(response: Response) -> String {
        assert_eq!(response.status(), 200);
        String::from_utf8(response.body()).unwrap()
    }

    #[test]
    fn only_available_pages_have_links() {
        let live = live();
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
        ] {
            let response = alone.answer(&live, &get(path));
            assert_eq!(response.status(), 404);
            assert!(String::from_utf8(response.body()).unwrap().contains(name));
        }
    }

    #[test]
    fn pages_files_and_commands_share_one_router() {
        let live = live();
        let collection = Collection::open(Sources {
            watch: true,
            ..Sources::default()
        })
        .unwrap();
        let player = Player::new(collection);
        let together = Services::default()
            .player(page, move |request| player.answer(request))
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
}
