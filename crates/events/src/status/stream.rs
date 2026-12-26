use super::shorten::shorten;
use crate::{
    json,
    queue::{Limits, LineQueue, Sink},
};
use serde::Serialize;
use std::{
    fs::File,
    io::{self, ErrorKind, Write},
    thread,
    time::Duration,
};

const MAX_WAITING_LINES: usize = 64;
const MAX_WAITING_BYTES: usize = 16 * 1024 * 1024;
const CLOSE_TIMEOUT: Duration = Duration::from_millis(250);

/// A way to stdout or stderr that cannot disturb a recording.
///
/// A writer thread of its own delivers the lines, so sending never waits for
/// the reader. Up to 64 lines wait for a slow reader. When there are more, or
/// when the reader closes the stream or its disk is full, delivery ends without
/// a word: the reader has got an unbroken beginning, and the session log has
/// everything. [`close`](Self::close) waits at most 0.25 seconds.
///
/// A pipe or socket gets each JSON line in one piece or not at all, also if the
/// process ends while the reader is stalled. For this a line is limited to the
/// size that the system writes atomically. A longer event is shortened, keeps
/// its identity and first cause, and has the key `details_omitted`.
/// A missing key means nothing then.
pub struct StatusStream {
    /// Nothing if the stream could not be opened.
    lines: Option<LineQueue>,
    line_limit: Option<usize>,
}

impl StatusStream {
    pub fn stdout() -> Self {
        Self::duplicate(&io::stdout())
    }

    pub fn stderr() -> Self {
        Self::duplicate(&io::stderr())
    }

    #[cfg(unix)]
    fn duplicate(stream: &impl std::os::fd::AsFd) -> Self {
        let owned = stream.as_fd().try_clone_to_owned();
        owned.map_or_else(|_| Self::disabled(), |fd| Self::new(fd.into()))
    }

    #[cfg(windows)]
    fn duplicate(stream: &impl std::os::windows::io::AsHandle) -> Self {
        let owned = stream.as_handle().try_clone_to_owned();
        owned.map_or_else(|_| Self::disabled(), |handle| Self::new(handle.into()))
    }

    pub fn new(file: File) -> Self {
        let line_limit = atomic_line_limit(&file);
        let limits = Limits {
            lines: MAX_WAITING_LINES,
            bytes: MAX_WAITING_BYTES,
        };
        Self {
            lines: LineQueue::start("status-output", limits, Destination(file)).ok(),
            line_limit,
        }
    }

    /// A stream that drops everything.
    pub fn disabled() -> Self {
        Self {
            lines: None,
            line_limit: None,
        }
    }

    /// Sends an event as one line, shortened if it is too long. `label` is
    /// empty or the first part of its `message`, as for [`shorten`].
    pub(super) fn send_json(&self, event: &impl Serialize, label: &str) {
        let line = json::line(event);
        self.send_text(match self.line_limit {
            // The line end is written too.
            Some(limit) if line.len() >= limit => {
                shorten(&json::fields(event), label, limit.saturating_sub(1))
            }
            _ => line,
        });
    }

    /// Sends one or more lines without the last line end.
    pub(super) fn send_text(&self, mut text: String) {
        text.push('\n');
        if let Some(lines) = &self.lines {
            // The session goes on without a reader.
            let _ = lines.offer(text.into_bytes());
        }
    }

    pub fn close(self) {
        if let Some(lines) = self.lines {
            lines.close(CLOSE_TIMEOUT);
        }
    }
}

struct Destination(File);

impl Sink for Destination {
    fn write_line(&mut self, mut line: &[u8]) -> io::Result<()> {
        while !line.is_empty() {
            match self.0.write(line) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(written) => line = &line[written..],
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                // Another process that shares the stream made it non-blocking.
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

/// The longest line, with its end, that is never split. Regular files and
/// terminals have no limit.
#[cfg(unix)]
fn atomic_line_limit(file: &File) -> Option<usize> {
    use rustix::{fs, net::sockopt, pipe::PIPE_BUF};

    match fs::FileType::from_raw_mode(fs::fstat(file).ok()?.st_mode) {
        fs::FileType::Fifo => Some(PIPE_BUF),
        // A small part of the buffer, such as that of a service manager.
        fs::FileType::Socket => {
            let buffer = sockopt::socket_send_buffer_size(file).ok()?;
            Some(PIPE_BUF.min(buffer / 4))
        }
        _ => None,
    }
}

#[cfg(not(unix))]
fn atomic_line_limit(_: &File) -> Option<usize> {
    None
}
