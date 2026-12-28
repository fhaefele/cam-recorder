//! The live page, as part of the program.

use cam_recorder_web::{Page, Request, Response, SCRIPT, STYLE, SVG, file, shared_file};

pub(crate) fn answer(request: &Request, player: bool) -> Option<Response> {
    let (content_type, text) = match request.path.as_str() {
        "/" => return Some(Page::Live.serve(request, include_str!("../page/index.html"), player)),
        "/live/connection.js" => (SCRIPT, include_str!("../page/connection.js")),
        "/live/display.js" => (SCRIPT, include_str!("../page/display.js")),
        "/live/focus.js" => (SCRIPT, include_str!("../page/focus.js")),
        "/live/icon.svg" => (SVG, include_str!("../page/icon.svg")),
        "/live/live.css" => (STYLE, include_str!("../page/live.css")),
        "/live/main.js" => (SCRIPT, include_str!("../page/main.js")),
        "/live/stage.js" => (SCRIPT, include_str!("../page/stage.js")),
        "/live/warnings.js" => (SCRIPT, include_str!("../page/warnings.js")),
        _ => return shared_file(request),
    };
    Some(file(request, content_type, text))
}
