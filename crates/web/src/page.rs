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

/// The same navigation on both pages when the recorder serves them together.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Live,
    Player,
}

impl Page {
    pub fn serve(self, request: &Request, template: &'static str, together: bool) -> Response {
        if request.method != Method::Get {
            return Response::error(405, "method not allowed");
        }
        let (before, after) = template
            .split_once("<!-- navigation -->")
            .expect("page navigation");
        let links = if together {
            [Self::Live, Self::Player]
                .map(|page| page.link(self, true))
                .concat()
        } else {
            self.link(self, false)
        };
        Response::new(
            HTML,
            vec![
                before.as_bytes().into(),
                links.into_bytes().into(),
                include_str!("../page/layout.html").as_bytes().into(),
                after.as_bytes().into(),
            ],
        )
    }

    fn link(self, current: Self, together: bool) -> String {
        let (name, icon) = match self {
            Self::Live => (
                "Live",
                r#"<rect x="3" y="6" width="12" height="12" rx="2"/><path d="m15 11 6-3v8l-6-3z"/>"#,
            ),
            Self::Player => (
                "Player",
                r#"<rect x="3" y="5" width="18" height="14" rx="2"/><path d="m10 9 5 3-5 3z"/>"#,
            ),
        };
        let path = if together && self == Self::Player {
            "/player"
        } else {
            "/"
        };
        let attributes = if self == current {
            r#" aria-current="page" rel="noopener""#
        } else if self == Self::Player {
            r#" target="_blank" rel="noopener" title="Open Player in a new tab""#
        } else {
            r#" rel="noopener""#
        };
        format!(
            r#"<a class="action" data-page="{name}" href="{path}"{attributes}><svg viewBox="0 0 24 24">{icon}</svg>{name}</a>"#
        )
    }
}
