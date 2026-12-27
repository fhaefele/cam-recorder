//! The page that plays recordings, as part of the program.

use cam_recorder_web::{Page, Request, Response, SCRIPT, STYLE, SVG, file, shared_file};

/// Below this path are the files that only this page loads.
const FILES: &str = "/player/";

/// The page itself. The program decides at which path, because it can have
/// others.
pub fn page(request: &Request) -> Response {
    Page::Player.serve(
        request,
        include_str!("../page/index.html"),
        request.path == "/player",
    )
}

pub(crate) fn file_of_page(request: &Request) -> Option<Response> {
    let Some(name) = request.path.strip_prefix(FILES) else {
        return shared_file(request);
    };
    let (content_type, text) = match name {
        "api.js" => (SCRIPT, include_str!("../page/api.js")),
        "collection.js" => (SCRIPT, include_str!("../page/collection.js")),
        "latest.js" => (SCRIPT, include_str!("../page/latest.js")),
        "main.js" => (SCRIPT, include_str!("../page/main.js")),
        "playhead.js" => (SCRIPT, include_str!("../page/playhead.js")),
        "player.css" => (STYLE, include_str!("../page/player.css")),
        "stage.js" => (SCRIPT, include_str!("../page/stage.js")),
        "icon.svg" => (SVG, include_str!("../page/icon.svg")),
        _ => return None,
    };
    Some(file(request, content_type, text))
}
