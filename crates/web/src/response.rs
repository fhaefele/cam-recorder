use serde::Serialize;
use std::{
    any::Any,
    borrow::Borrow,
    io::{self, ErrorKind, Write},
    net::TcpStream,
    ops::Deref,
    sync::Arc,
    time::{Duration, Instant},
};

/// How far a browser may fall behind [`SLOWEST_BYTES_PER_SECOND`].
const LONGEST_DELAY: Duration = Duration::from_secs(5);
/// A browser that reads more slowly on the whole is given up.
const SLOWEST_BYTES_PER_SECOND: u64 = 1 << 20;
/// The most that is written at once. On macOS, the time limit of a write starts
/// again whenever the browser takes a part of it, so a browser that reads a little
/// now and then could hold a large one for minutes.
const LARGEST_WRITE: usize = 64 << 10;

/// Pages run no script and show no image from elsewhere, and no other page can
/// embed them or read what the server sends.
const HEADERS: &str = "Cache-Control: no-store\r\n\
     X-Content-Type-Options: nosniff\r\n\
     Content-Security-Policy: default-src 'self'; img-src 'self' blob:; object-src 'none'; \
     base-uri 'none'; form-action 'none'; frame-ancestors 'none'\r\n\
     Cross-Origin-Resource-Policy: same-origin\r\n\
     Referrer-Policy: no-referrer\r\n";

/// A part of an answer. Several answers can share one.
#[derive(Clone)]
pub enum Piece {
    Static(&'static [u8]),
    Owned(Vec<u8>),
    Shared(Arc<dyn AsRef<[u8]> + Send + Sync>),
}

impl Deref for Piece {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Static(bytes) => bytes,
            Self::Owned(bytes) => bytes,
            Self::Shared(bytes) => (**bytes).as_ref(),
        }
    }
}

impl Borrow<[u8]> for Piece {
    fn borrow(&self) -> &[u8] {
        self
    }
}

impl From<&'static [u8]> for Piece {
    fn from(bytes: &'static [u8]) -> Self {
        Self::Static(bytes)
    }
}

impl From<Vec<u8>> for Piece {
    fn from(bytes: Vec<u8>) -> Self {
        Self::Owned(bytes)
    }
}

/// An answer to one request.
pub struct Response {
    status: u16,
    content_type: &'static str,
    body: Vec<Piece>,
    _held: Option<Box<dyn Any + Send>>,
}

impl Response {
    pub fn new(content_type: &'static str, body: Vec<Piece>) -> Self {
        Self {
            status: 200,
            content_type,
            body,
            _held: None,
        }
    }

    pub fn json(content: &impl Serialize) -> Self {
        match serde_json::to_vec(content) {
            Ok(text) => Self::new("application/json", vec![text.into()]),
            Err(error) => Self::error(500, &error.to_string()),
        }
    }

    /// An error as `{"error": "…"}`.
    pub fn error(status: u16, problem: &str) -> Self {
        let text = serde_json::json!({ "error": problem }).to_string();
        Self {
            status,
            ..Self::new("application/json", vec![text.into_bytes().into()])
        }
    }

    /// Keeps something until the answer is sent or given up, such as a share of a
    /// memory limit.
    pub fn holding(self, held: impl Send + 'static) -> Self {
        Self {
            _held: Some(Box::new(held)),
            ..self
        }
    }

    pub fn status(&self) -> u16 {
        self.status
    }

    pub fn body(&self) -> Vec<u8> {
        self.body.concat()
    }

    pub(crate) fn send(
        &self,
        mut stream: &TcpStream,
        instance: Option<&str>,
        keep_alive: bool,
    ) -> io::Result<()> {
        let length: u64 = self.body.iter().map(|piece| piece.len() as u64).sum();
        let echo = instance.map_or_else(String::new, |id| format!("X-Cam-Instance: {id}\r\n"));
        let connection = if keep_alive { "keep-alive" } else { "close" };
        let head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {length}\r\n{echo}{HEADERS}Connection: {connection}\r\n\r\n",
            self.status,
            reason(self.status),
            self.content_type,
        );
        let start = Instant::now();
        let mut sent = 0_u64;
        let pieces = self.body.iter().map(|piece| &**piece);
        for mut piece in [head.as_bytes()].into_iter().chain(pieces) {
            while !piece.is_empty() {
                // A write that ends early has sent something, but that must not
                // win more time than it is worth.
                let earned = Duration::from_millis(sent * 1000 / SLOWEST_BYTES_PER_SECOND);
                let remaining = (LONGEST_DELAY + earned).saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    return Err(ErrorKind::TimedOut.into());
                }
                stream.set_write_timeout(Some(remaining))?;
                match stream.write(&piece[..piece.len().min(LARGEST_WRITE)]) {
                    Ok(0) => return Err(ErrorKind::WriteZero.into()),
                    Ok(count) => {
                        sent += count as u64;
                        piece = &piece[count..];
                    }
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        410 => "Gone",
        413 => "Content Too Large",
        414 => "URI Too Long",
        422 => "Unprocessable Content",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    }
}
