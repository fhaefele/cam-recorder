use crate::{
    request::{self, Refusal, Request},
    response::Response,
};
use std::{
    collections::BTreeMap,
    io,
    net::{Ipv4Addr, TcpListener, TcpStream},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread,
    time::Duration,
};

/// A browser opens up to six connections per page.
const MAX_CONNECTIONS: usize = 32;
/// How long [`RunningServer::stop`] waits after it has cut all connections.
#[cfg(unix)]
const CUT_TIME: Duration = Duration::from_millis(500);

/// An HTTP server for browsers on this machine.
///
/// - It listens on the loopback address only. Another machine needs a tunnel.
/// - Requests that name another host, or that come from a page of another site,
///   are refused. So are requests with a body or an excessive length.
/// - Every connection has its own thread and carries one request. There are at
///   most 32, and none can last without end: neither a browser that sends nor one
///   that reads too slowly keeps its connection.
pub struct Server {
    listener: TcpListener,
    port: u16,
}

impl Server {
    /// Port 0 lets the system choose.
    pub fn bind(port: u16) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
        let port = listener.local_addr()?.port();
        Ok(Self { listener, port })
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
        let port = self.port;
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
        Ok(RunningServer { port, connections })
    }

    /// Returns when the server is stopped.
    fn accept(
        &self,
        answer: &Arc<impl Fn(&Request) -> Response + Send + Sync + 'static>,
        connections: &Arc<Connections>,
    ) {
        loop {
            let accepted = self.listener.accept();
            if connections.lock().is_stopping {
                return;
            }
            let Ok((stream, _)) = accepted else {
                // Either this connection is gone already, or the system has no
                // free descriptor. Both pass.
                thread::sleep(Duration::from_millis(20));
                continue;
            };
            let stream = Arc::new(stream);
            let Some(place) = Place::take(connections, &stream) else {
                refuse(&stream);
                continue;
            };
            let answer = Arc::clone(answer);
            // Without a thread the connection closes, and the browser says so.
            let _ = thread::Builder::new()
                .name("web request".into())
                .spawn(move || {
                    // The place is given back last, when nothing is in use.
                    let (_place, stream, answer) = (place, stream, answer);
                    serve_connection(&stream, &*answer);
                });
        }
    }
}

/// A server that answers requests in the background, also if this is dropped.
#[cfg(unix)]
pub struct RunningServer {
    port: u16,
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
        // Whoever waits for a connection looks up only when there is one.
        let address = (Ipv4Addr::LOCALHOST, self.port).into();
        let _ = TcpStream::connect_timeout(&address, CUT_TIME / 2);
        if self.connections.wait_for_end(grace) {
            return true;
        }
        for stream in self.connections.lock().open.values() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        self.connections.wait_for_end(CUT_TIME / 2)
    }
}

fn serve_connection(stream: &TcpStream, answer: &dyn Fn(&Request) -> Response) {
    let _ = stream.set_nodelay(true);
    match request::read(stream) {
        Ok(request) => {
            // Nothing of the connection is used after a panic, and what `answer`
            // shares between requests must be sound after one.
            let result = catch_unwind(AssertUnwindSafe(|| answer(&request)));
            let result = result.unwrap_or_else(|_| Response::error(500, "the request failed"));
            // A browser that does not wait for its answer misses nothing.
            let _ = result.send(stream);
        }
        Err(Refusal::Silent) => {}
        Err(Refusal::Status(status, problem)) => {
            if Response::error(status, problem).send(stream).is_ok() {
                let _ = request::discard_rest(stream);
            }
        }
    }
}

/// Runs where new connections are accepted, so it must not wait. The answer is
/// small enough for the buffer of a new connection.
fn refuse(stream: &TcpStream) {
    if stream.set_nonblocking(true).is_ok() {
        let answer = Response::error(503, "too many connections");
        let _ = answer.send(stream);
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
        if state.open.len() == MAX_CONNECTIONS {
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
