use crate::{
    request::{self, Refusal, Request},
    response::Response,
};
use std::{
    io,
    net::{Ipv4Addr, TcpListener, TcpStream},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

/// A browser opens up to six connections per page.
const MAX_CONNECTIONS: usize = 32;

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
        let answer = Arc::new(answer);
        let connections = Arc::new(AtomicUsize::new(0));
        loop {
            let Ok((stream, _)) = self.listener.accept() else {
                // Either this connection is gone already, or the system has no
                // free descriptor. Both pass.
                thread::sleep(Duration::from_millis(20));
                continue;
            };
            let Some(place) = Place::take(&connections) else {
                refuse(stream);
                continue;
            };
            let answer = Arc::clone(&answer);
            // Without a thread the connection closes, and the browser says so.
            let _ = thread::Builder::new()
                .name("web request".into())
                .spawn(move || {
                    let _place = place;
                    serve_connection(stream, &*answer);
                });
        }
    }
}

fn serve_connection(mut stream: TcpStream, answer: &dyn Fn(&Request) -> Response) {
    let _ = stream.set_nodelay(true);
    match request::read(&mut stream) {
        Ok(request) => {
            // Nothing of the connection is used after a panic, and what `answer`
            // shares between requests must be sound after one.
            let result = catch_unwind(AssertUnwindSafe(|| answer(&request)));
            let result = result.unwrap_or_else(|_| Response::error(500, "the request failed"));
            // A browser that does not wait for its answer misses nothing.
            let _ = result.send(&mut stream);
        }
        Err(Refusal::Silent) => {}
        Err(Refusal::Status(status, problem)) => {
            if Response::error(status, problem).send(&mut stream).is_ok() {
                let _ = request::discard_rest(&mut stream);
            }
        }
    }
}

/// Runs where new connections are accepted, so it must not wait. The answer is
/// small enough for the buffer of a new connection.
fn refuse(mut stream: TcpStream) {
    if stream.set_nonblocking(true).is_ok() {
        let answer = Response::error(503, "too many connections");
        let _ = answer.send(&mut stream);
    }
}

/// One of the connections that are possible at a time.
struct Place(Arc<AtomicUsize>);

impl Place {
    fn take(taken: &Arc<AtomicUsize>) -> Option<Self> {
        let free = |taken| (taken < MAX_CONNECTIONS).then_some(taken + 1);
        let result = taken.try_update(Ordering::Relaxed, Ordering::Relaxed, free);
        result.ok().map(|_| Self(Arc::clone(taken)))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}
