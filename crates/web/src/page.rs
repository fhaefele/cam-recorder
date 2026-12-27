//! Files that the pages have in common, below `/shared/`.

use crate::{Method, Request, Response};

/// A script, style or image that the page of the Player and the live page load.
/// Nothing if the path is another one.
pub fn shared_file(request: &Request) -> Option<Response> {
    let (content_type, text) = match request.path.strip_prefix("/shared/")? {
        "packet.js" => (SCRIPT, include_str!("../page/packet.js")),
        "stage.js" => (SCRIPT, include_str!("../page/stage.js")),
        "startup.js" => (SCRIPT, include_str!("../page/startup.js")),
        "style.css" => (STYLE, include_str!("../page/style.css")),
        "view.js" => (SCRIPT, include_str!("../page/view.js")),
        _ => return None,
    };
    Some(file(request, content_type, text))
}

pub const HTML: &str = "text/html; charset=utf-8";
pub const SCRIPT: &str = "text/javascript; charset=utf-8";
pub const STYLE: &str = "text/css; charset=utf-8";
pub const SVG: &str = "image/svg+xml";

/// A file that is a part of the program.
pub fn file(request: &Request, content_type: &'static str, text: &'static str) -> Response {
    if request.method != Method::Get {
        return Response::error(405, "method not allowed");
    }
    Response::new(content_type, vec![text.as_bytes().into()])
}
