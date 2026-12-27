//! The page that plays recordings, as part of the program.

use cam_recorder_web::{Method, Request, Response};

/// Below this path are the files that the page loads.
const FILES: &str = "/player/";

/// The page itself. The program decides at which path, because it can have
/// others.
pub fn page(request: &Request) -> Response {
    if request.method == Method::Get {
        file(
            "text/html; charset=utf-8",
            include_str!("../page/index.html"),
        )
    } else {
        Response::error(405, "method not allowed")
    }
}

pub(crate) fn file_of_page(request: &Request) -> Option<Response> {
    let script = "text/javascript; charset=utf-8";
    let (content_type, text) = match request.path.strip_prefix(FILES)? {
        "api.js" => (script, include_str!("../page/api.js")),
        "collection.js" => (script, include_str!("../page/collection.js")),
        "latest.js" => (script, include_str!("../page/latest.js")),
        "main.js" => (script, include_str!("../page/main.js")),
        "playhead.js" => (script, include_str!("../page/playhead.js")),
        "stage.js" => (script, include_str!("../page/stage.js")),
        "startup.js" => (script, include_str!("../page/startup.js")),
        "style.css" => ("text/css; charset=utf-8", include_str!("../page/style.css")),
        "icon.svg" => ("image/svg+xml", include_str!("../page/icon.svg")),
        _ => return None,
    };
    if request.method != Method::Get {
        return Some(Response::error(405, "method not allowed"));
    }
    Some(file(content_type, text))
}

fn file(content_type: &'static str, text: &'static str) -> Response {
    Response::new(content_type, vec![text.as_bytes().into()])
}
