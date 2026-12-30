//! The upstream is fixed at startup. Never forward a browser's cookies, Host,
//! credentials or routing headers, even to the selected local server.

use crate::access::{self, Role};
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
    sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit},
    time::{sleep, timeout},
};

const BAD: StatusCode = StatusCode::BAD_GATEWAY;
const BUSY: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
const INSTANCE: &str = "x-cam-instance";
const LIMIT: Duration = Duration::from_secs(10);
const MAX_TEMPLATE: usize = 128 << 10;
const PAGE_WAIT: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub(crate) struct Backend {
    port: u16,
    instance: Arc<str>,
    assets: Arc<str>,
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
        // This backend serves one fixed upstream instance. Give its files
        // new URLs even if a different gateway later serves the same port.
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|_| "cannot generate the asset version")?;
        Ok(Self {
            port,
            instance: instance.into(),
            assets: format!("/assets/{:032x}", u128::from_be_bytes(random)).into(),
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

    /// One connection slot for the lifetime of a single WebSocket, including
    /// time spent waiting for acknowledgements. Never pool it across viewers.
    pub(crate) fn live(&self) -> Result<Live<'_>, StatusCode> {
        Ok(Live {
            backend: self,
            _slot: self.requests.try_acquire().map_err(|_| BUSY)?,
            upstream: None,
        })
    }

    pub(crate) async fn proxy(
        &self,
        method: Method,
        target: &PathAndQuery,
        body: Bytes,
        role: Role,
    ) -> Result<Response, StatusCode> {
        if target.as_str().len() > 4096 {
            return Err(StatusCode::URI_TOO_LONG);
        }
        let file;
        let versioned = access::versioned_asset(target.path());
        let target = if let Some((prefix, path)) = versioned {
            if method != Method::GET || target.query().is_some() || !body.is_empty() {
                return Err(StatusCode::BAD_REQUEST);
            }
            if prefix != self.assets.as_ref() {
                return Err(StatusCode::CONFLICT);
            }
            file = path.parse().map_err(|_| BAD)?;
            &file
        } else {
            target
        };
        let path = target.path();
        let limit = match path {
            "/api/frame" | "/api/live" => 137 << 20,
            // HTML gets a separate small copy to identify the role.
            "/" | "/player" => MAX_TEMPLATE,
            _ => 8 << 20,
        };
        let (parts, mut bytes) = self.fetch(method, target, body, limit).await?;
        let cache = versioned.is_some()
            && parts.status == StatusCode::OK
            && cacheable(path, parts.headers.get(header::CONTENT_TYPE));
        if parts.status.is_success() && matches!(path, "/" | "/player") {
            let marker = match role {
                Role::Viewer => "viewer",
                Role::Operator => "operator",
            };
            let template = std::str::from_utf8(&bytes).map_err(|_| BAD)?;
            let (before, after) = template.split_once("<html lang=\"en\">").ok_or(BAD)?;
            let html = format!("{before}<html lang=\"en\" data-remote=\"{marker}\">{after}");
            bytes = Bytes::from(version_links(&html, &self.assets).unwrap_or(html));
        } else if cache
            && path.ends_with(".js")
            && bytes.len() <= MAX_TEMPLATE
            && let Some(script) =
                version_links(std::str::from_utf8(&bytes).map_err(|_| BAD)?, &self.assets)
        {
            bytes = Bytes::from(script);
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
        if cache {
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("private, max-age=600, immutable"),
            );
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
        timeout(LIMIT, async {
            // Three streams leave five slots. A browser can fetch six modules
            // at once and a single failed import prevents the page starting.
            // Only static reads can wait. Never queue commands or image polls.
            let _slot =
                if method == Method::GET && body.is_empty() && access::static_page(target.path()) {
                    let Ok(Ok(slot)) = timeout(PAGE_WAIT, self.requests.acquire()).await else {
                        return Err(BUSY);
                    };
                    slot
                } else {
                    self.requests.try_acquire().map_err(|_| BUSY)?
                };
            let reply = local(self.port, method, target, body, Some(&self.instance)).await?;
            self.receive(target, reply, limit).await
        })
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
    }

    async fn receive(
        &self,
        target: &PathAndQuery,
        reply: axum::http::Response<Incoming>,
        limit: usize,
    ) -> Result<(axum::http::response::Parts, Bytes), StatusCode> {
        if reply.headers().get(INSTANCE).map(|h| h.as_bytes()) != Some(self.instance.as_bytes()) {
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
    }
}

fn cacheable(path: &str, content_type: Option<&header::HeaderValue>) -> bool {
    let Some(value) = content_type.and_then(|value| value.to_str().ok()) else {
        return false;
    };
    match value.split(';').next() {
        Some("text/javascript" | "application/javascript") => path.ends_with(".js"),
        Some("text/css") => path.ends_with(".css"),
        Some("image/svg+xml") => path.ends_with(".svg"),
        _ => false,
    }
}

/// Relative imports (including dynamic ones) already inherit the versioned
/// directory. Only quoted absolute references to known static files need a
/// prefix. Bound the extra copy even if a future page repeats many links.
fn version_links(source: &str, prefix: &str) -> Option<String> {
    let mut output = String::new();
    let mut copied = 0;
    for (offset, quote) in source.match_indices(['\'', '"']) {
        let start = offset + 1;
        let rest = &source[start..];
        if rest.starts_with('/')
            && let Some((path, _)) = rest.split_once(quote)
            && access::asset(path)
        {
            // The original, unversioned paths still work without caching.
            if output.len() - copied + prefix.len() > 4096 {
                return None;
            }
            if copied == 0 {
                output.reserve_exact(source.len() + 4096);
            }
            output.push_str(&source[copied..start]);
            output.push_str(prefix);
            copied = start;
        }
    }
    if copied == 0 {
        return None;
    }
    output.push_str(&source[copied..]);
    Some(output)
}

type Upstream = (
    http1::SendRequest<Full<Bytes>>,
    http1::Connection<TokioIo<TcpStream>, Full<Bytes>>,
);

pub(crate) struct Live<'a> {
    backend: &'a Backend,
    _slot: SemaphorePermit<'a>,
    upstream: Option<Upstream>,
}

impl Live<'_> {
    /// One poll at a time under the stream's deadline, including the first
    /// connect. Drive Hyper here so dropping the stream closes the socket
    /// without leaving a background task. Any failure ends the stream.
    pub(crate) async fn next(&mut self, query: &str) -> Result<Bytes, StatusCode> {
        let target = format!("/api/live?{query}").parse().map_err(|_| BAD)?;
        let backend = self.backend;
        let request = local_request(backend.port, &target, Some(&backend.instance))
            .method(Method::GET)
            .header(header::CONNECTION, "keep-alive")
            .body(Full::new(Bytes::new()))
            .map_err(|_| BAD)?;
        if self.upstream.is_none() {
            self.upstream = Some(dial(backend.port).await?);
        }
        let last = {
            let (client, connection) = self.upstream.as_mut().ok_or(BAD)?;
            let poll = async {
                client.ready().await.map_err(|_| BAD)?;
                let reply = client.send_request(request).await.map_err(|_| BAD)?;
                let (parts, bytes) = backend
                    .receive(&target, reply, crate::stream::MAX_PACKET)
                    .await?;
                if !parts.status.is_success() {
                    return Err(BAD);
                }
                Ok(bytes)
            };
            // A graceful HTTP close can coincide with the final status.
            // Hyper may already have handed all bytes to the response future.
            // Still check the instance, content length and complete body.
            tokio::pin!(poll);
            tokio::select! {
                result = &mut poll => return result,
                _ = connection => poll.await,
            }
        };
        // Never poll a completed driver again.
        self.upstream = None;
        last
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

async fn dial(port: u16) -> Result<Upstream, StatusCode> {
    let tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|_| BAD)?;
    http1::handshake(TokioIo::new(tcp)).await.map_err(|_| BAD)
}

fn local_request(
    port: u16,
    target: &PathAndQuery,
    instance: Option<&str>,
) -> axum::http::request::Builder {
    let path = if instance.is_some() {
        format!("/remote{target}")
    } else {
        target.to_string()
    };
    let mut request = Request::builder()
        .uri(path)
        .header(header::HOST, format!("127.0.0.1:{port}"));
    if let Some(id) = instance {
        request = request.header(INSTANCE, id);
    }
    request
}

async fn local(
    port: u16,
    method: Method,
    target: &PathAndQuery,
    body: Bytes,
    instance: Option<&str>,
) -> Result<axum::http::Response<Incoming>, StatusCode> {
    let (mut client, connection) = dial(port).await?;
    tokio::spawn(timeout(LIMIT, connection));
    let mut request = local_request(port, target, instance)
        .method(method)
        .header(header::CONNECTION, "close");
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
    async fn live_reuses_one_worker_per_stream_and_releases_the_slot_on_disconnect() {
        let server = Server::bind(0).unwrap();
        let port = server.port();
        let (send, workers) = std::sync::mpsc::channel();
        let running = server
            .start(move |request| {
                assert_eq!(request.path, "/api/live");
                assert_eq!(request.method, cam_recorder_web::Method::Get);
                assert!(request.body.is_empty());
                send.send(std::thread::current().id()).unwrap();
                Page::json(&request.query.get("seen"))
            })
            .unwrap();
        let backend = Backend::connect(port).await.unwrap();
        let slots = backend.requests.available_permits();
        let budget = backend.memory.available_permits();

        timeout(LIMIT, async {
            let mut first = backend.live().unwrap();
            let mut second = backend.live().unwrap();
            assert_eq!(backend.requests.available_permits(), slots - 2);

            let one = first.next("seen=1").await.unwrap();
            assert_eq!(one, "\"1\"");
            let worker = workers.try_recv().unwrap();
            assert_eq!(second.next("seen=2").await.unwrap(), "\"2\"");
            assert_ne!(workers.try_recv().unwrap(), worker);
            drop(second);

            for seen in 3..9 {
                let packet = first.next(&format!("seen={seen}")).await.unwrap();
                assert_eq!(packet.as_ref(), format!("\"{seen}\"").as_bytes());
                assert_eq!(workers.try_recv().unwrap(), worker);
            }
            assert_eq!(backend.requests.available_permits(), slots - 1);
            assert_eq!(backend.memory.available_permits(), budget - one.len());
            drop(one);
            assert_eq!(backend.memory.available_permits(), budget);

            // The server can stop even with the gateway waiting between polls.
            assert!(running.stop(Duration::ZERO));
            assert!(first.next("seen=9").await.is_err());
        })
        .await
        .unwrap();
        assert_eq!(backend.requests.available_permits(), slots);
        assert!(workers.try_recv().is_err());
    }

    #[tokio::test]
    async fn closing_the_http_connection_does_not_discard_a_complete_reply() {
        use hyper::{server::conn::http1, service::service_fn};
        use std::convert::Infallible;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let serve = async {
            let instance = "a".repeat(48);
            let probe = serde_json::json!({"instance":instance}).to_string();
            for body in [probe, "last status".to_owned()] {
                let (tcp, _) = listener.accept().await.unwrap();
                let service = service_fn(|_| async {
                    Ok::<_, Infallible>(
                        axum::http::Response::builder()
                            .header(INSTANCE, instance.as_str())
                            .body(Full::new(Bytes::from(body.clone())))
                            .unwrap(),
                    )
                });
                http1::Builder::new()
                    .keep_alive(false)
                    .serve_connection(TokioIo::new(tcp), service)
                    .await
                    .unwrap();
            }
        };
        let receive = async {
            let backend = Backend::connect(port).await.unwrap();
            let mut live = backend.live().unwrap();
            assert_eq!(live.next("seen=1").await.unwrap(), "last status");
        };
        timeout(LIMIT, async {
            tokio::join!(serve, receive);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_sixth_module_can_wait_for_a_slot_with_three_live_streams() {
        use std::{
            pin::pin,
            task::{Context, Poll, Waker},
        };

        let server = Server::bind(0).unwrap();
        let port = server.port();
        let running = server
            .start(|request| {
                assert_eq!(request.path, "/live/main.js");
                assert_eq!(request.method, cam_recorder_web::Method::Get);
                assert!(request.body.is_empty());
                Page::new("application/javascript", vec![b"export {}".to_vec().into()])
            })
            .unwrap();
        let backend = Backend::connect(port).await.unwrap();
        let streams: [_; 3] = std::array::from_fn(|_| backend.live().unwrap());
        let four = backend.requests.try_acquire_many(4).unwrap();
        let fifth = backend.requests.try_acquire().unwrap();
        assert_eq!(backend.requests.available_permits(), 0);

        // Poll once, without sleeping or depending on scheduler timing.
        let module = PathAndQuery::from_static("/live/main.js");
        let mut sixth = pin!(backend.proxy(Method::GET, &module, Bytes::new(), Role::Viewer));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(sixth.as_mut().poll(&mut cx).is_pending());
        for (method, path, body) in [
            (Method::GET, "/api/live", Bytes::new()),
            (Method::GET, "/api/tuning", Bytes::new()),
            (Method::POST, "/api/tuning", Bytes::from_static(b"{}")),
            (Method::POST, "/api/focus", Bytes::new()),
            (Method::GET, "/live/main.js", Bytes::from_static(b"body")),
        ] {
            let target = PathAndQuery::from_static(path);
            let mut request = pin!(backend.proxy(method, &target, body, Role::Operator));
            assert!(
                matches!(request.as_mut().poll(&mut cx), Poll::Ready(Err(BUSY))),
                "{path}"
            );
        }
        drop(fifth);
        let page = sixth.await.unwrap();
        assert_eq!(
            page.into_body().collect().await.unwrap().to_bytes(),
            "export {}"
        );
        assert_eq!(backend.requests.available_permits(), 1);
        drop((four, streams));
        assert_eq!(backend.requests.available_permits(), 8);
        assert!(running.stop(Duration::from_secs(1)));
    }

    #[test]
    fn only_known_file_references_change() {
        let source = r#"import('/shared/view.js'); fetch('/api/state'); open("/player"); import('./settings.js');"#;
        assert_eq!(
            version_links(source, "/example").unwrap(),
            r#"import('/example/shared/view.js'); fetch('/api/state'); open("/player"); import('./settings.js');"#
        );
    }

    #[tokio::test]
    async fn the_two_pages_share_versioned_assets_but_never_cache_private_replies() {
        use cam_recorder_web::{Page as App, SCRIPT, SVG, file, shared_file};

        let server = Server::bind(0).unwrap();
        let port = server.port();
        let running = server
            .start(|request| match request.path.as_str() {
                "/" => {
                    App::Live.serve(request, include_str!("../../preview/page/index.html"), true)
                }
                "/player" => App::Player.serve(
                    request,
                    include_str!("../../playback/page/index.html"),
                    true,
                ),
                "/live/main.js" => {
                    file(request, SCRIPT, include_str!("../../preview/page/main.js"))
                }
                "/player/main.js" => {
                    file(request, SCRIPT, include_str!("../../playback/page/main.js"))
                }
                "/live/settings.js" | "/player/api.js" => file(request, SCRIPT, "export {}"),
                "/live/icon.svg" => file(request, SVG, "<svg/>"),
                "/api/live" | "/api/frame" | "/api/state" | "/live/fields.js" => Page::json(&true),
                _ => shared_file(request).unwrap_or_else(|| Page::error(404, "unknown file")),
            })
            .unwrap();
        let backend = Backend::connect(port).await.unwrap();
        let prefix = &backend.assets;
        let get = async |path: &str, status, policy: &str| {
            let target = path.parse().unwrap();
            let response = backend
                .proxy(Method::GET, &target, Bytes::new(), Role::Viewer)
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{path}");
            assert_eq!(response.headers()[header::CACHE_CONTROL], policy, "{path}");
            let body = response.into_body().collect().await.unwrap().to_bytes();
            String::from_utf8(body.to_vec()).unwrap()
        };
        let cached = "private, max-age=600, immutable";
        for (page, app, child) in [("/", "live", "settings"), ("/player", "player", "api")] {
            let html = get(page, StatusCode::OK, "no-store").await;
            assert!(html.contains(r#"data-remote="viewer""#));
            assert!(html.contains(r#"href="/player""#));
            assert!(html.contains(&format!(r#"href="{prefix}/shared/style.css""#)));
            let entry = format!("{prefix}/{app}/main.js");
            assert!(html.contains(&format!(r#"src="{entry}""#)));
            let script = get(&entry, StatusCode::OK, cached).await;
            assert!(script.contains(&format!("from '{prefix}/shared/view.js'")));
            assert!(script.contains(&format!("'./{child}.js'")));
            get(
                &format!("{prefix}/{app}/{child}.js"),
                StatusCode::OK,
                cached,
            )
            .await;
        }
        for file in ["/shared/view.js", "/shared/style.css", "/live/icon.svg"] {
            get(&format!("{prefix}{file}"), StatusCode::OK, cached).await;
        }
        for path in ["/api/live", "/api/frame", "/api/state", "/live/main.js"] {
            get(path, StatusCode::OK, "no-store").await;
        }
        get(
            &format!("{prefix}/live/fields.js"),
            StatusCode::OK,
            "no-store",
        )
        .await;
        get(
            &format!("{prefix}/player/icon.svg"),
            StatusCode::NOT_FOUND,
            "no-store",
        )
        .await;

        let next = Backend::connect(port).await.unwrap();
        let old = format!("{prefix}/live/main.js").parse().unwrap();
        assert_eq!(
            next.proxy(Method::GET, &old, Bytes::new(), Role::Viewer)
                .await
                .unwrap_err(),
            StatusCode::CONFLICT
        );
        let query = format!("{prefix}/live/main.js?x=1").parse().unwrap();
        assert_eq!(
            backend
                .proxy(Method::GET, &query, Bytes::new(), Role::Viewer)
                .await
                .unwrap_err(),
            StatusCode::BAD_REQUEST
        );
        assert!(running.stop(Duration::from_secs(1)));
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
