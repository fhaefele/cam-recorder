//! Authenticate the browser here. The recorder never sees a login or a cookie.

use aws_lc_rs::hmac;
use axum::{
    body::to_bytes,
    extract::Request,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
};
use std::fmt::Write;

const CODE_LENGTH: usize = 64;
const FORM: &str = "application/x-www-form-urlencoded";
const STREAM: &str = "/api/stream";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Role {
    Viewer,
    Operator,
}

pub(crate) struct Access {
    authority: String,
    cookie_prefix: String,
    viewer: Login,
    operator: Option<Login>,
}

impl Access {
    pub(crate) fn new(
        authority: String,
        viewer: String,
        operator: Option<String>,
    ) -> Result<Self, &'static str> {
        if operator.as_ref() == Some(&viewer) {
            return Err("viewing and operating require different access codes");
        }
        // Browsers share cookies across ports. Keep simultaneous Live and
        // Player logins distinct. Each gateway still verifies its own key.
        let port = authority
            .parse::<axum::http::uri::Authority>()
            .map_err(|_| "invalid HTTPS authority")?
            .port_u16()
            .unwrap_or(443);
        Ok(Self {
            authority,
            cookie_prefix: format!("__Host-cam-recorder-{port}="),
            viewer: Login::new(&viewer)?,
            operator: operator.as_deref().map(Login::new).transpose()?,
        })
    }

    /// Only a successful result may be forwarded. The gateway itself answers
    /// login requests, including on a server with no recorder connected.
    pub(crate) async fn authorize(&self, request: &mut Request) -> Result<Role, Response> {
        if !self.same_origin(request) {
            return Err(StatusCode::FORBIDDEN.into_response());
        }
        let path = request.uri().path();
        let get = request.method() == Method::GET;
        if matches!(path, "/login" | "/login/player") {
            if request.uri().query().is_some() {
                return Err(StatusCode::BAD_REQUEST.into_response());
            }
            let player = path == "/login/player";
            return Err(if get {
                form(player, false)
            } else if request.method() == Method::POST {
                self.sign_in(request, player).await
            } else {
                StatusCode::METHOD_NOT_ALLOWED.into_response()
            });
        }
        if get && path == "/login.css" {
            return Err((
                [(header::CONTENT_TYPE, "text/css")],
                include_str!("login.css"),
            )
                .into_response());
        }
        let Some(role) = self.role(request.headers()) else {
            if get && matches!(path, "/" | "/player") {
                return Err(form(path == "/player", false));
            }
            return Err(StatusCode::UNAUTHORIZED.into_response());
        };
        if !allowed(role, request.method(), path) {
            // Live stops polling if the settings panel is unavailable.
            let status = if get && path == "/api/tuning" {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::FORBIDDEN
            };
            return Err((
                status,
                [(header::CONTENT_TYPE, "application/json")],
                r#"{"error":"This action is unavailable with your remote access."}"#,
            )
                .into_response());
        }
        for name in [
            header::COOKIE,
            header::AUTHORIZATION,
            header::PROXY_AUTHORIZATION,
        ] {
            request.headers_mut().remove(name);
        }
        Ok(role)
    }

    fn same_origin(&self, request: &Request) -> bool {
        // Accept only origin-form requests. The gateway has one configured
        // HTTPS authority, independent of Host or any forwarding headers.
        if request.uri().authority().is_some() || request.uri().scheme().is_some() {
            return false;
        }
        let headers = request.headers();
        let matches_host = |name: &str| {
            self.authority.eq_ignore_ascii_case(name)
                || self
                    .authority
                    .strip_suffix(":443")
                    .is_some_and(|host| host.eq_ignore_ascii_case(name))
        };
        if !one(headers, "host").is_some_and(matches_host) {
            return false;
        }
        if headers.contains_key("sec-fetch-site")
            && !matches!(one(headers, "sec-fetch-site"), Some("same-origin" | "none"))
        {
            return false;
        }
        let stream = request.uri().path() == STREAM;
        if headers.contains_key(header::UPGRADE) && !stream {
            return false;
        }
        if headers.contains_key(header::ORIGIN) {
            return one(headers, "origin")
                .and_then(|origin| origin.strip_prefix("https://"))
                .is_some_and(matches_host);
        }
        request.method() == Method::GET && !stream
    }

    async fn sign_in(&self, request: &mut Request, player: bool) -> Response {
        if one(request.headers(), "content-type") != Some(FORM)
            || request.headers().contains_key(header::CONTENT_ENCODING)
        {
            return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
        }
        // Lowercase hex is unchanged by form encoding. Accept exactly one
        // field, never an address parameter, a second code or a file upload.
        let body = std::mem::take(request.body_mut());
        let Ok(body) = to_bytes(body, b"code=".len() + CODE_LENGTH).await else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let Some(code) = body
            .strip_prefix(b"code=")
            .filter(|code| code.len() == CODE_LENGTH)
        else {
            return form(player, true);
        };
        let Some((_, login)) = self.logins().find(|(_, login)| login.matches(code)) else {
            return form(player, true);
        };
        let Some(cookie) = login.issue(&self.cookie_prefix) else {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
        let mut response = Redirect::to(if player { "/player" } else { "/" }).into_response();
        response.headers_mut().insert(header::SET_COOKIE, cookie);
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        response
    }

    fn logins(&self) -> impl Iterator<Item = (Role, &Login)> {
        std::iter::once((Role::Viewer, &self.viewer))
            .chain(self.operator.as_ref().map(|login| (Role::Operator, login)))
    }

    fn role(&self, headers: &HeaderMap) -> Option<Role> {
        let cookies = one(headers, "cookie")?;
        let mut values = cookies
            .split(';')
            .filter_map(|pair| pair.trim().strip_prefix(&self.cookie_prefix));
        let value = values.next()?;
        if values.next().is_some() {
            return None;
        }
        let (nonce, tag) = value.split_once('.')?;
        if !hex(nonce, 32) || !hex(tag, 64) {
            return None;
        }
        let mut bytes = [0; 32];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&tag[2 * i..2 * i + 2], 16).ok()?;
        }
        self.logins().find_map(|(role, login)| {
            hmac::verify(&login.key, nonce.as_bytes(), &bytes)
                .ok()
                .map(|()| role)
        })
    }
}

/// A missing, non-ASCII or repeated header cannot establish identity.
fn one<'a>(headers: &'a HeaderMap, name: &'static str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

fn hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

/// Each role has a new, independent key on every gateway start. Store only
/// the verifier for its 64-byte code. Cookies sign a fresh 32-byte hex nonce
/// for each login, so there is no growing server-side session list.
struct Login {
    key: hmac::Key,
    verifier: hmac::Tag,
}

impl Login {
    fn new(code: &str) -> Result<Self, &'static str> {
        if !hex(code, CODE_LENGTH) {
            return Err("each access code must be 64 lowercase hexadecimal characters");
        }
        let mut random = [0; 32];
        getrandom::fill(&mut random).map_err(|_| "cannot generate the gateway cookie key")?;
        let key = hmac::Key::new(hmac::HMAC_SHA256, &random);
        let verifier = hmac::sign(&key, code.as_bytes());
        Ok(Self { key, verifier })
    }

    fn matches(&self, code: &[u8]) -> bool {
        hmac::verify(&self.key, code, self.verifier.as_ref()).is_ok()
    }

    fn issue(&self, cookie_prefix: &str) -> Option<HeaderValue> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).ok()?;
        let nonce = format!("{:032x}", u128::from_be_bytes(bytes));
        let mut value = format!("{cookie_prefix}{nonce}.");
        for byte in hmac::sign(&self.key, nonce.as_bytes()).as_ref() {
            write!(value, "{byte:02x}").ok()?;
        }
        value.push_str("; Path=/; Secure; HttpOnly; SameSite=Strict");
        let mut header = HeaderValue::from_str(&value).ok()?;
        header.set_sensitive(true);
        Some(header)
    }
}

/// New recorder routes need an explicit decision here. Neither role changes
/// the local Player's default recording through /api/selection.
fn allowed(role: Role, method: &Method, path: &str) -> bool {
    if *method == Method::POST {
        return role == Role::Operator
            && matches!(
                path,
                "/api/tuning" | "/api/bandwidth" | "/api/display" | "/api/focus" | "/api/viewport"
            );
    }
    if *method != Method::GET {
        return false;
    }
    match path {
        "/api/tuning" | "/api/tuning/tuned-session.toml" => role == Role::Operator,
        STREAM | "/api/live" | "/api/state" | "/api/collection" | "/api/recording"
        | "/api/publication" | "/api/frame" => true,
        _ => static_page(path) || versioned_asset(path).is_some(),
    }
}

/// The HTML pages and the files browsers fetch to start them.
pub(crate) fn static_page(path: &str) -> bool {
    matches!(path, "/" | "/player") || asset(path)
}

/// Both roles still need to sign in. The backend checks that this prefix
/// belongs to the current gateway before fetching the file.
pub(crate) fn versioned_asset(path: &str) -> Option<(&str, &str)> {
    let (prefix, file) = path.split_at_checked("/assets/".len() + 32)?;
    (hex(prefix.strip_prefix("/assets/")?, 32) && asset(file)).then_some((prefix, file))
}

pub(crate) fn asset(path: &str) -> bool {
    matches!(
        path,
        "/live/commands.js"
            | "/live/connection.js"
            | "/live/display.js"
            | "/live/fields.js"
            | "/live/focus.js"
            | "/live/icon.svg"
            | "/live/live.css"
            | "/live/main.js"
            | "/live/region.js"
            | "/live/settings.css"
            | "/live/settings.js"
            | "/live/stage.js"
            | "/live/warnings.js"
            | "/player/api.js"
            | "/player/collection.js"
            | "/player/latest.js"
            | "/player/main.js"
            | "/player/playhead.js"
            | "/player/player.css"
            | "/player/stage.js"
            | "/player/icon.svg"
            | "/shared/packet.js"
            | "/shared/stage.js"
            | "/shared/startup.js"
            | "/shared/style.css"
            | "/shared/view.js"
    )
}

fn form(player: bool, failed: bool) -> Response {
    let action = if player { "/login/player" } else { "/login" };
    let message = if failed {
        "That code was not accepted. Try again."
    } else {
        ""
    };
    let page = include_str!("login.html")
        .replace("{action}", action)
        .replace("{message}", message);
    let status = if failed {
        StatusCode::UNAUTHORIZED
    } else {
        StatusCode::OK
    };
    let headers = [
        (header::CACHE_CONTROL, "no-store"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
        ),
        // A no-referrer form can send a null Origin. Keep it on this origin.
        (header::REFERRER_POLICY, "same-origin"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    (status, headers, Html(page)).into_response()
}

#[cfg(test)]
mod tests;
