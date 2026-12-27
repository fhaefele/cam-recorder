//! The live page, as part of the program.

use cam_recorder_web::{HTML, Request, Response, SCRIPT, STYLE, SVG, file, shared_file};

pub(crate) fn answer(request: &Request) -> Response {
    let (content_type, text) = match request.path.as_str() {
        "/" => (HTML, include_str!("../page/index.html")),
        "/live/connection.js" => (SCRIPT, include_str!("../page/connection.js")),
        "/live/display.js" => (SCRIPT, include_str!("../page/display.js")),
        "/live/icon.svg" => (SVG, include_str!("../page/icon.svg")),
        "/live/live.css" => (STYLE, include_str!("../page/live.css")),
        "/live/main.js" => (SCRIPT, include_str!("../page/main.js")),
        "/live/stage.js" => (SCRIPT, include_str!("../page/stage.js")),
        "/live/warnings.js" => (SCRIPT, include_str!("../page/warnings.js")),
        _ => {
            let shared = shared_file(request);
            return shared.unwrap_or_else(|| Response::error(404, "not found"));
        }
    };
    file(request, content_type, text)
}
