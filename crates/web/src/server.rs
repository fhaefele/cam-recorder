use crate::{
    request::{self, Method, Refusal, Request},
    response::Response,
};
use std::{
    collections::BTreeMap,
    io,
    net::{Ipv4Addr, TcpListener, TcpStream},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, UNIX_EPOCH},
};

/// Distinguish listeners even if the same process reuses a port in one clock tick.
fn new_instance() -> Arc<str> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = UNIX_EPOCH.elapsed().unwrap_or_default().as_nanos();
    format!("{pid:08x}{nanos:024x}{sequence:016x}").into()
}

/// A browser opens up to six connections per page.
const MAX_CONNECTIONS: usize = 32;
/// How long [`RunningServer::stop`] waits after it has cut all connections.
#[cfg(unix)]
const CUT_TIME: Duration = Duration::from_millis(500);

/// An HTTP server for browsers on this machine.
///
/// - It listens on loopback only. Another machine needs a tunnel or gateway.
/// - Requests that name another host, or that come from a page of another site,
///   are refused. Only tuning commands may carry a body, up to 32 KiB.
/// - Up to 32 connections have one worker each. Each carries one request
///   except for a gateway's Live stream. The time limit for each request
///   includes waiting for it to start. Each answer has its own write limit.
///
/// A gateway can read the server's identifier from `GET /api/instance` once,
/// then prefix each path with `/remote` and send `X-Cam-Instance` with that
/// identifier. A new server on the same port will refuse those requests.
/// Check for the same header before forwarding the answer. The identifier
/// grants no access.
///
/// For a Live stream only, send successive HTTP/1.1 `GET /remote/api/live`
/// requests with Host, X-Cam-Instance and Connection: keep-alive. Wait for
/// the complete answer before the next request. Any other route needs a
/// separate connection.
pub struct Server {
    listener: TcpListener,
    port: u16,
    instance: Arc<str>,
}

impl Server {
    /// The listener thread and one worker per open connection.
    pub const MAX_THREADS: usize = MAX_CONNECTIONS + 1;

    /// The listener, all active connections and one just accepted for refusal.
    pub const MAX_OPEN_SOCKETS: usize = MAX_CONNECTIONS + 2;

    /// Port 0 lets the system choose.
    pub fn bind(port: u16) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
        let port = listener.local_addr()?.port();
        Ok(Self {
            listener,
            port,
            instance: new_instance(),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port)
    }

    /// Answers requests until the process ends. A panic of `answer` ends only its
    /// request.
    pub fn serve(self, answer: impl Fn(&Request) -> Response + Send + Sync + 'static) -> ! {
        let (answer, connections) = (Arc::new(answer), Arc::default());
        loop {
            self.accept(&answer, &connections);
        }
    }

    /// Like [`Self::serve`], but on threads of its own and until it is stopped.
    /// The threads have the priority of the calling one.
    ///
    /// Only on Unix, because Windows does not reliably end a read or write that waits
    /// when [`RunningServer::stop`] cuts its connection.
    #[cfg(unix)]
    pub fn start(
        self,
        answer: impl Fn(&Request) -> Response + Send + Sync + 'static,
    ) -> io::Result<RunningServer> {
        // A stop must work even when no new connection can be opened.
        self.listener.set_nonblocking(true)?;
        let connections = Arc::new(Connections::default());
        connections.lock().is_accepting = true;
        let accepting = Arc::clone(&connections);
        thread::Builder::new()
            .name("web server".into())
            .spawn(move || {
                self.accept(&Arc::new(answer), &accepting);
                drop(self);
                accepting.lock().is_accepting = false;
                accepting.changed.notify_all();
            })?;
        Ok(RunningServer { connections })
    }

    /// Returns when the server is stopped.
    fn accept(
        &self,
        answer: &Arc<impl Fn(&Request) -> Response + Send + Sync + 'static>,
        connections: &Arc<Connections>,
    ) {
        while !connections.lock().is_stopping {
            let stream = match self.listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) => {
                    let delay = if error.kind() == io::ErrorKind::WouldBlock {
                        Duration::from_millis(5)
                    } else {
                        // A connection went away or the system has no free descriptor.
                        Duration::from_millis(20)
                    };
                    let _ = connections.changed.wait_timeout_while(
                        connections.lock(),
                        delay,
                        |state| !state.is_stopping,
                    );
                    continue;
                }
            };
            // Some systems inherit the listener's nonblocking mode.
            if stream.set_nonblocking(false).is_err() {
                continue;
            }
            let stream = Arc::new(stream);
            let Some(place) = Place::take(connections, &stream) else {
                refuse(&stream);
                continue;
            };
            let answer = Arc::clone(answer);
            let instance = Arc::clone(&self.instance);
            // Without a thread the connection closes, and the browser says so.
            let _ = thread::Builder::new()
                .name("web request".into())
                .spawn(move || {
                    // The place is given back last, when nothing is in use.
                    let (slot, stream, answer) = (place, stream, answer);
                    serve_connection(&stream, &instance, &*answer, &slot.connections);
                });
        }
    }
}

/// A server that answers requests in the background, also if this is dropped.
#[cfg(unix)]
pub struct RunningServer {
    connections: Arc<Connections>,
}

#[cfg(unix)]
impl RunningServer {
    /// Frees the port and ends all connections. Answers on their way have the
    /// time `grace` to arrive, then they are cut.
    ///
    /// Returns within half a second after `grace`. `false` means that a request
    /// is still being worked on, which only its `answer` can end.
    pub fn stop(self, grace: Duration) -> bool {
        self.connections.lock().is_stopping = true;
        self.connections.changed.notify_all();
        if self.connections.wait_for_end(grace) {
            return true;
        }
        for stream in self.connections.lock().open.values() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        self.connections.wait_for_end(CUT_TIME)
    }
}

fn serve_connection(
    stream: &TcpStream,
    instance: &str,
    answer: &dyn Fn(&Request) -> Response,
    connections: &Connections,
) {
    let _ = stream.set_nodelay(true);
    let mut live_only = false;
    loop {
        let incoming = match request::read(stream, instance, live_only) {
            Ok(incoming) => incoming,
            Err(Refusal::Silent) => return,
            Err(Refusal::Status(status, problem)) => {
                if Response::error(status, problem)
                    .send(stream, None, false)
                    .is_ok()
                {
                    let _ = request::discard_rest(stream);
                }
                return;
            }
        };
        if live_only && connections.lock().is_stopping {
            return;
        }
        let request = incoming.request;
        let result = match (request.method, request.path.as_str()) {
            (Method::Get, "/api/instance") => {
                Response::json(&serde_json::json!({ "instance": instance }))
            }
            (_, "/api/instance") => Response::error(405, "method not allowed"),
            // Nothing of the connection is used after a panic, and what
            // `answer` shares between requests must be sound after one.
            _ => catch_unwind(AssertUnwindSafe(|| answer(&request)))
                .unwrap_or_else(|_| Response::error(500, "the request failed")),
        };
        // A browser that does not wait for its answer misses nothing.
        let again =
            incoming.live_stream && result.status() == 200 && !connections.lock().is_stopping;
        if result
            .send(stream, incoming.bound.then_some(instance), again)
            .is_err()
            || !again
        {
            return;
        }
        // Drop this answer and its memory permit before waiting again.
        live_only = true;
    }
}

/// Runs where new connections are accepted, so it must not wait. The answer is
/// small enough for the buffer of a new connection.
fn refuse(stream: &TcpStream) {
    if stream.set_nonblocking(true).is_ok() {
        let answer = Response::error(503, "too many connections");
        let _ = answer.send(stream, None, false);
    }
}

#[derive(Default)]
struct Connections {
    state: Mutex<State>,
    /// Something has ended.
    changed: Condvar,
}

#[derive(Default)]
struct State {
    #[cfg(unix)]
    is_accepting: bool,
    is_stopping: bool,
    last_id: u64,
    open: BTreeMap<u64, Arc<TcpStream>>,
}

impl Connections {
    fn lock(&self) -> MutexGuard<'_, State> {
        // Every change is complete before anything can panic.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(unix)]
    fn wait_for_end(&self, limit: Duration) -> bool {
        let is_active = |state: &mut State| state.is_accepting || !state.open.is_empty();
        let result = self
            .changed
            .wait_timeout_while(self.lock(), limit, is_active)
            .unwrap_or_else(PoisonError::into_inner);
        !result.1.timed_out()
    }
}

/// One of the connections that are possible at a time.
struct Place {
    connections: Arc<Connections>,
    id: u64,
}

impl Place {
    fn take(connections: &Arc<Connections>, stream: &Arc<TcpStream>) -> Option<Self> {
        let mut state = connections.lock();
        if state.is_stopping || state.open.len() == MAX_CONNECTIONS {
            return None;
        }
        state.last_id += 1;
        let id = state.last_id;
        state.open.insert(id, Arc::clone(stream));
        Some(Self {
            connections: Arc::clone(connections),
            id,
        })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.connections.lock().open.remove(&self.id);
        self.connections.changed.notify_all();
    }
}

#[cfg(all(test, unix))]
#[test]
fn an_idle_server_can_stop_without_connecting_to_itself() {
    let mut server = Server::bind(0).unwrap();
    let port = server.port();
    // The listener still works, but its advertised port cannot be dialled.
    server.port = 0;
    let running = server.start(|_| Response::json(&())).unwrap();
    assert!(running.stop(Duration::ZERO));
    assert!(Server::bind(port).is_ok());
}
