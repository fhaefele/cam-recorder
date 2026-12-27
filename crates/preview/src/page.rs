//! The live page, as part of the program.

use cam_recorder_web::{Method, Request, Response};

pub(crate) fn answer(request: &Request) -> Response {
    let script = "text/javascript; charset=utf-8";
    let (content_type, text) = match request.path.as_str() {
        "/" => (
            "text/html; charset=utf-8",
            include_str!("../page/index.html"),
        ),
        "/live/main.js" => (script, include_str!("../page/main.js")),
        _ => return Response::error(404, "not found"),
    };
    if request.method != Method::Get {
        return Response::error(405, "method not allowed");
    }
    Response::new(content_type, vec![text.as_bytes().into()])
}
