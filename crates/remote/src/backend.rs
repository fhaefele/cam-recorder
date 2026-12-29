//! The upstream is fixed at startup. Never forward a browser's cookies, Host,
//! credentials or routing headers, even to the selected local server.

use crate::access::Role;
use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header, uri::PathAndQuery},
    response::Response,
};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{body::Incoming, client::conn::http1};
use hyper_util::rt::TokioIo;
use std::{net::Ipv4Addr, sync::Arc, time::Duration};
use tokio::{
    net::TcpStream,
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{sleep, timeout},
};

const BAD: StatusCode = StatusCode::BAD_GATEWAY;
const BUSY: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
const INSTANCE: &str = "x-cam-instance";
const LIMIT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub(crate) struct Backend {
    port: u16,
    instance: Arc<str>,
    requests: Arc<Semaphore>,
    encoders: Arc<Semaphore>,
    // Bound complete response bodies, including those still in the TLS writer.
    memory: Arc<Semaphore>,
}

impl Backend {
    pub(crate) async fn connect(port: u16) -> Result<Self, &'static str> {
        let instance = probe(port)
            .await
            .ok_or("local address must serve a running recorder or Player with remote support")?;
        Ok(Self {
            port,
            instance: instance.into(),
            requests: Arc::new(Semaphore::new(8)),
            encoders: Arc::new(Semaphore::new(2)),
            memory: Arc::new(Semaphore::new(192 << 20)),
        })
    }

    // A momentary busy response should not end a session. An instance change
    // ends it immediately, even when the new server uses the very same port.
    pub(crate) async fn monitor(&self) {
        let mut misses = 0;
        loop {
            sleep(Duration::from_secs(2)).await;
            match probe(self.port).await {
                Some(value) if value.as_str() != self.instance.as_ref() => return,
                Some(_) => misses = 0,
                None => {
                    misses += 1;
                    if misses == 5 {
                        return;
                    }
                }
            }
        }
    }

    pub(crate) async fn live(&self, query: &str) -> Result<Bytes, ()> {
        let target = format!("/api/live?{query}").parse().map_err(|_| ())?;
        let (parts, bytes) = self
            .fetch(
                Method::GET,
                &target,
                Bytes::new(),
                crate::stream::MAX_PACKET,
            )
            .await
            .map_err(|_| ())?;
        if !parts.status.is_success() {
            return Err(());
        }
        Ok(bytes)
    }

    pub(crate) async fn proxy(
        &self,
        method: Method,
        target: &PathAndQuery,
        body: Bytes,
        role: Role,
    ) -> Result<Response, StatusCode> {
        let path = target.path();
        let limit = match path {
            "/api/frame" | "/api/live" => 137 << 20,
            // HTML gets a separate small copy to identify the role.
            "/" | "/player" => 128 << 10,
            _ => 8 << 20,
        };
        if target.as_str().len() > 4096 {
            return Err(StatusCode::URI_TOO_LONG);
        }

        let (parts, mut bytes) = self.fetch(method, target, body, limit).await?;
        if parts.status.is_success() && matches!(path, "/" | "/player") {
            let marker = match role {
                Role::Viewer => "viewer",
                Role::Operator => "operator",
            };
            let template = std::str::from_utf8(&bytes).map_err(|_| BAD)?;
            let (before, after) = template.split_once("<html lang=\"en\">").ok_or(BAD)?;
            bytes = Bytes::from(format!(
                "{before}<html lang=\"en\" data-remote=\"{marker}\">{after}"
            ));
        }
        let mut response = Response::new(Body::from(bytes));
        *response.status_mut() = parts.status;
        for key in [
            header::CONTENT_TYPE,
            header::CACHE_CONTROL,
            header::CONTENT_SECURITY_POLICY,
            header::X_CONTENT_TYPE_OPTIONS,
            header::HeaderName::from_static("cross-origin-resource-policy"),
        ] {
            if let Some(value) = parts.headers.get(&key) {
                response.headers_mut().insert(key, value.clone());
            }
        }
        response.headers_mut().insert(
            header::REFERRER_POLICY,
            header::HeaderValue::from_static("same-origin"),
        );
        Ok(response)
    }

    async fn fetch(
        &self,
        method: Method,
        target: &PathAndQuery,
        body: Bytes,
        limit: usize,
    ) -> Result<(axum::http::response::Parts, Bytes), StatusCode> {
        let _slot = self.requests.try_acquire().map_err(|_| BUSY)?;
        timeout(LIMIT, async {
            let reply = local(self.port, method, target, body, Some(&self.instance)).await?;
            if reply.headers().get(INSTANCE).map(|h| h.as_bytes()) != Some(self.instance.as_bytes())
            {
                return Err(if reply.status() == StatusCode::GONE {
                    StatusCode::GONE
                } else {
                    BAD
                });
            }
            let length = size(&reply, limit)?;
            let permit = self
                .memory
                .clone()
                .try_acquire_many_owned(length.max(1) as u32)
                .map_err(|_| BUSY)?;
            let (parts, body) = reply.into_parts();
            let mut reserved = Reserved {
                data: read(body, length).await?,
                _permit: permit,
            };
            // Finish reading and release the local image before doing any
            // optional work for the remote browser. Never queue encoding jobs.
            if parts.status.is_success()
                && length <= crate::stream::MAX_PACKET
                && let Some(factor) = overview_factor(target)
                && let Ok(slot) = self.encoders.clone().try_acquire_owned()
            {
                // A cancelled request does not stop a running blocking task.
                // Keep both budgets until the encoder has let go of the input.
                reserved = tokio::task::spawn_blocking(move || {
                    let _slot = slot;
                    if let Some(smaller) = crate::reduce::overview(&reserved.data, factor) {
                        reserved.data = smaller;
                    }
                    reserved
                })
                .await
                .map_err(|_| BAD)?;
            }
            Ok((parts, Bytes::from_owner(reserved)))
        })
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
    }
}

// Both the HTTP and streaming paths use this check. Reject unknown or
// escaped field names rather than mistake an inspection view for a grid.
fn overview_factor(target: &PathAndQuery) -> Option<usize> {
    if target.path() != "/api/live" {
        return None;
    }
    let mut factor = None;
    for field in target.query()?.split('&') {
        match field.split_once('=')? {
            ("quality", n @ ("2" | "4" | "8")) if factor.is_none() => factor = n.parse().ok(),
            ("client" | "session" | "generation" | "seen" | "version" | "independent", _) => {}
            _ => return None,
        }
    }
    factor
}

struct Reserved {
    data: Vec<u8>,
    _permit: OwnedSemaphorePermit,
}
impl AsRef<[u8]> for Reserved {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

async fn probe(port: u16) -> Option<String> {
    timeout(Duration::from_secs(2), async {
        let target = PathAndQuery::from_static("/api/instance");
        let reply = local(port, Method::GET, &target, Bytes::new(), None)
            .await
            .ok()?;
        if reply.status() != StatusCode::OK {
            return None;
        }
        let length = size(&reply, 256).ok()?;
        let data = read(reply.into_body(), length).await.ok()?;
        let json: serde_json::Value = serde_json::from_slice(&data).ok()?;
        let s = json["instance"].as_str()?;
        (s.len() == 48 && s.bytes().all(|c| c.is_ascii_hexdigit())).then(|| s.to_owned())
    })
    .await
    .ok()
    .flatten()
}

fn size(reply: &axum::http::Response<Incoming>, limit: usize) -> Result<usize, StatusCode> {
    reply
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse().ok())
        .filter(|&n| n <= limit)
        .ok_or(BAD)
}

async fn read(mut body: Incoming, length: usize) -> Result<Vec<u8>, StatusCode> {
    let mut data = Vec::with_capacity(length);
    while let Some(frame) = body.frame().await {
        let chunk = frame.map_err(|_| BAD)?.into_data().map_err(|_| BAD)?;
        if chunk.len() > length - data.len() {
            return Err(BAD);
        }
        data.extend_from_slice(&chunk);
    }
    if data.len() != length {
        return Err(BAD);
    }
    Ok(data)
}

async fn local(
    port: u16,
    method: Method,
    target: &PathAndQuery,
    body: Bytes,
    instance: Option<&str>,
) -> Result<axum::http::Response<Incoming>, StatusCode> {
    let tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|_| BAD)?;
    let (mut client, connection) = http1::handshake(TokioIo::new(tcp)).await.map_err(|_| BAD)?;
    tokio::spawn(timeout(LIMIT, connection));
    let path = if instance.is_some() {
        format!("/remote{target}")
    } else {
        target.to_string()
    };
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, format!("127.0.0.1:{port}"))
        .header(header::CONNECTION, "close");
    if let Some(id) = instance {
        request = request.header(INSTANCE, id);
    }
    if !body.is_empty() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    let request = request
        .body(Full::new(body))
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    client.send_request(request).await.map_err(|_| BAD)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use cam_recorder_web::{Response as Page, Server};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn only_a_plain_live_overview_can_be_reduced() {
        let plain = "/api/live?client=abc&independent=1&quality=4";
        assert_eq!(overview_factor(&plain.parse().unwrap()), Some(4));
        for other in [
            "crop",
            "%63rop",
            "histogram",
            "compare",
            "quality",
            "unknown",
        ] {
            assert_eq!(
                overview_factor(&format!("{plain}&{other}=2").parse().unwrap()),
                None
            );
        }
        assert_eq!(
            overview_factor(&PathAndQuery::from_static("/api/frame?quality=8")),
            None
        );
    }

    #[tokio::test]
    async fn relay_marks_pages_and_never_switches_instances() {
        let server = Server::bind(0).unwrap();
        let port = server.port();
        let running = server
            .start(|request| match request.path.as_str() {
                "/" => Page::new(
                    "text/html",
                    vec![b"<html lang=\"en\"><body>".to_vec().into()],
                ),
                "/api/tuning" => Page::new("application/json", vec![request.body.clone().into()]),
                _ => Page::error(404, "unknown page"),
            })
            .unwrap();
        let mut backend = Backend::connect(port).await.unwrap();
        let page = backend
            .proxy(
                Method::GET,
                &PathAndQuery::from_static("/"),
                Bytes::new(),
                Role::Viewer,
            )
            .await
            .unwrap();
        assert_eq!(page.headers()[header::REFERRER_POLICY], "same-origin");
        assert_eq!(
            page.into_body().collect().await.unwrap().to_bytes(),
            "<html lang=\"en\" data-remote=\"viewer\"><body>"
        );
        let update = PathAndQuery::from_static("/api/tuning");
        let body = Bytes::from_static(b"{}");
        let post = backend
            .proxy(Method::POST, &update, body.clone(), Role::Operator)
            .await
            .unwrap();
        assert_eq!(post.into_body().collect().await.unwrap().to_bytes(), body);
        assert!(running.stop(Duration::from_secs(1)));

        // Direct the old client at a fresh server, without depending on the OS
        // making the previous port reusable immediately.
        let other = Server::bind(0).unwrap();
        backend.port = other.port();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let replacement = other
            .start(move |_| {
                observed.fetch_add(1, Ordering::Relaxed);
                Page::json(&true)
            })
            .unwrap();
        assert_eq!(
            backend
                .proxy(Method::POST, &update, body, Role::Operator)
                .await
                .unwrap_err(),
            StatusCode::GONE
        );
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(replacement.stop(Duration::from_secs(1)));
    }
}
