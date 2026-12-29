//! A separate HTTPS process for one already running recorder or Player.
//! The local recorder and Player retain their own budgets and control rules.

mod access;
mod backend;
mod reduce;
mod stream;

use access::Access;
use axum::{
    Router,
    extract::{FromRequestParts, Request, State, WebSocketUpgrade},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use backend::Backend;
use clap::Parser;
use hyper::server::conn::http1;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use std::{
    fs::File,
    io::{self, Read},
    net::SocketAddrV4,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};
use tokio::{net::TcpListener, sync::Semaphore, time::timeout};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    },
};

/// Share one local Live or Player server with authenticated browsers over HTTPS.
/// Stop this process to disconnect remote viewers. The recorder keeps running.
#[derive(Parser)]
#[command(version)]
struct Options {
    /// Port in the local URL printed by the recorder or Player.
    #[arg(long)]
    local_port: u16,
    /// IPv4 address and port to serve on, for example 192.0.2.1:8443.
    #[arg(long)]
    listen: SocketAddrV4,
    /// DNS name or IPv4 address covered by the HTTPS certificate, without port.
    #[arg(long)]
    name: String,
    /// Certificate and intermediate certificates in PEM format.
    #[arg(long)]
    certificate: PathBuf,
    /// Private key in PEM format. Keep this file private.
    #[arg(long)]
    key: PathBuf,
    /// Private file containing a random viewer code (64 lowercase hex digits).
    #[arg(long)]
    viewer_code: PathBuf,
    /// Separate private code file to allow remote operators to tune cameras.
    #[arg(long)]
    operator_code: Option<PathBuf>,
}

fn authority(name: &str, port: u16) -> Result<String, &'static str> {
    if port == 0
        || name.len() > 253
        || name.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
    {
        return Err("supply a certificate name and a nonzero listening port");
    }
    let mut name = name.to_ascii_lowercase();
    if port != 443 {
        name.push_str(&format!(":{port}"));
    }
    Ok(name)
}

fn private_file(path: &Path) -> Result<File, &'static str> {
    let file = File::open(path).map_err(|_| "cannot open the key or code file")?;
    let metadata = file
        .metadata()
        .map_err(|_| "cannot inspect the key or code file")?;
    if !metadata.is_file() {
        return Err("expected a regular key or code file");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err("remove group and other permissions from private keys and code files");
        }
    }
    Ok(file)
}

fn code(path: &Path) -> Result<String, &'static str> {
    let mut s = String::new();
    private_file(path)?
        .take(67)
        .read_to_string(&mut s)
        .map_err(|_| "cannot read code file")?;
    Ok(s.strip_suffix("\r\n")
        .or_else(|| s.strip_suffix('\n'))
        .unwrap_or(&s)
        .to_string())
}

impl Options {
    fn tls(&self) -> Result<TlsAcceptor, &'static str> {
        let certs = CertificateDer::pem_file_iter(&self.certificate)
            .map_err(|_| "cannot open certificate")?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "invalid certificate")?;
        let key = PrivateKeyDer::from_pem_reader(io::BufReader::new(private_file(&self.key)?))
            .map_err(|_| "cannot read private key")?;
        let config = ServerConfig::builder_with_provider(
            tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .map_err(|_| "cannot configure TLS")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|_| "invalid certificate or private key")?;
        Ok(TlsAcceptor::from(Arc::new(config)))
    }
}

struct Gateway {
    access: Access,
    backend: Backend,
    streams: Arc<Semaphore>,
}

// Only the tuning route accepts a body. Preserve the local server's exact
// media contract before rebuilding the request with fresh headers.
fn valid_tuning(request: &Request) -> bool {
    let mut types = request.headers().get_all(header::CONTENT_TYPE).iter();
    request.uri().query().is_none()
        && !request.headers().contains_key(header::CONTENT_ENCODING)
        && types.next().is_some_and(|v| {
            v.as_bytes().eq_ignore_ascii_case(b"application/json")
                || v.as_bytes()
                    .eq_ignore_ascii_case(b"application/json; charset=utf-8")
        })
        && types.next().is_none()
}

async fn route(State(gateway): State<Arc<Gateway>>, mut request: Request) -> Response {
    let role = match timeout(
        Duration::from_secs(5),
        gateway.access.authorize(&mut request),
    )
    .await
    {
        Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
        Ok(Ok(role)) => role,
        Ok(Err(response)) => return response,
    };
    if request.uri().path() == "/api/stream" {
        let (mut parts, _) = request.into_parts();
        let Ok(upgrade) = WebSocketUpgrade::from_request_parts(&mut parts, &()).await else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        // Hyper releases the HTTP slot after upgrade. Keep a separate permit
        // through the last outstanding packet, including stalled readers.
        let Ok(permit) = gateway.streams.clone().try_acquire_owned() else {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
        return upgrade
            .max_message_size(512)
            .max_frame_size(512)
            .on_upgrade(move |socket| async move {
                let _permit = permit;
                stream::serve(socket, gateway.backend.clone()).await;
            });
    }
    let tuning = request.uri().path() == "/api/tuning" && request.method() == Method::POST;
    if tuning && !valid_tuning(&request) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let (parts, body) = request.into_parts();
    let Ok(Ok(bytes)) = timeout(Duration::from_secs(5), axum::body::to_bytes(body, 32 << 10)).await
    else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    if (tuning && bytes.is_empty()) || (!tuning && !bytes.is_empty()) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(target) = parts.uri.path_and_query() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    gateway
        .backend
        .proxy(parts.method, target, bytes, role)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}

async fn run(options: Options) -> Result<(), &'static str> {
    if options.listen.ip().is_unspecified()
        || options.listen.ip().is_multicast()
        || options.listen.ip().is_broadcast()
    {
        return Err("choose one local IPv4 interface");
    }
    let name = authority(&options.name, options.listen.port())?;
    let acceptor = options.tls()?;
    let access = Access::new(
        name.clone(),
        code(&options.viewer_code)?,
        options.operator_code.as_deref().map(code).transpose()?,
    )?;
    let backend = Backend::connect(options.local_port).await?;
    let listener = TcpListener::bind(options.listen)
        .await
        .map_err(|_| "cannot bind HTTPS listener")?;
    let app = Router::new().fallback(route).with_state(Arc::new(Gateway {
        access,
        backend: backend.clone(),
        streams: Arc::new(Semaphore::new(3)),
    }));
    let connections = Arc::new(Semaphore::new(24));
    let monitor = backend.monitor();
    tokio::pin!(monitor);
    println!("Remote viewer: https://{name}/");
    loop {
        let accepted = tokio::select! {
            _=&mut monitor=>return Ok(()),
            accepted=listener.accept()=>accepted,
        };
        let (tcp, _) = match accepted {
            Ok(stream) => stream,
            Err(error) => {
                if !matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
                ) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                continue;
            }
        };
        let Ok(slot) = Arc::clone(&connections).try_acquire_owned() else {
            continue;
        };
        let service = TowerToHyperService::new(app.clone());
        let tls = acceptor.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let _ = tcp.set_nodelay(true);
            let Ok(Ok(stream)) = timeout(Duration::from_secs(5), tls.accept(tcp)).await else {
                return;
            };
            let mut http = http1::Builder::new();
            http.timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(10))
                .max_headers(64)
                .max_buf_size(32 << 10);
            // Bound the lifetime of a stalled write as well as an idle client.
            let connection = http
                .serve_connection(TokioIo::new(stream), service)
                .with_upgrades();
            tokio::pin!(connection);
            if timeout(Duration::from_secs(300), &mut connection)
                .await
                .is_err()
            {
                // Retire keep-alive without interrupting an active operator command.
                connection.as_mut().graceful_shutdown();
                let _ = timeout(Duration::from_secs(30), connection).await;
            }
        });
    }
}

#[tokio::main(worker_threads = 2)]
async fn main() -> ExitCode {
    match run(Options::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("Cannot share the viewer. {message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tuning_keeps_the_local_json_contract() {
        let mut r = Request::post("/api/tuning")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(!valid_tuning(&r));
        r.headers_mut()
            .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        assert!(valid_tuning(&r));
        r.headers_mut()
            .append(header::CONTENT_TYPE, "text/plain".parse().unwrap());
        assert!(!valid_tuning(&r));
        r.headers_mut().insert(
            header::CONTENT_TYPE,
            "application/json; charset=utf-8".parse().unwrap(),
        );
        assert!(valid_tuning(&r));
        r.headers_mut()
            .insert(header::CONTENT_ENCODING, "gzip".parse().unwrap());
        assert!(!valid_tuning(&r));
        r.headers_mut().remove(header::CONTENT_ENCODING);
        *r.uri_mut() = "/api/tuning?field=1".parse().unwrap();
        assert!(!valid_tuning(&r));
    }

    #[test]
    fn canonical_https_origin() {
        assert_eq!(authority("Example.Org", 443).unwrap(), "example.org");
        assert_eq!(authority("127.0.0.1", 8443).unwrap(), "127.0.0.1:8443");
        for name in ["", "a:1", "a/b", "a.", "-a", "a@b"] {
            assert!(authority(name, 443).is_err());
        }
    }
}
