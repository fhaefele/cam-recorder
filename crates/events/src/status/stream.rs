use super::shorten::shorten;
use crate::{
    camera_output::left_out,
    json,
    queue::{Limits, LineQueue, OnWritten, Sink},
    report::write,
};
use serde::Serialize;
use std::{
    fs::File,
    io, mem,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const MAX_WAITING_LINES: usize = 64;
const MAX_WAITING_BYTES: usize = 16 * 1024 * 1024;
/// A shortened event of this size still has its outcome, see [`shorten`].
const LEAST_ROOM: usize = 512;
pub(super) const CLOSE_TIMEOUT: Duration = Duration::from_millis(250);

/// A way to stdout or stderr that cannot disturb a recording.
///
/// A writer thread of its own delivers the lines, so sending never waits for
/// the reader. Up to 64 lines wait for a slow reader. When there are more, or
/// when the reader closes the stream or its disk is full, delivery ends without
/// a word: the reader has got an unbroken beginning, and the session log has
/// everything. [`close`](Self::close) waits at most 0.25 seconds and tells what
/// is missing.
///
/// Extra lines, which nothing depends on, never use up the room of the others.
/// If the reader is slow, they are left out, and a note says how many.
///
/// A pipe or socket gets each JSON line in one piece or not at all, also if the
/// process ends while the reader is stalled. For this a line is limited to the
/// size that the system writes atomically. A longer event is shortened, keeps
/// its identity and first cause, and has the key `details_omitted`.
/// A missing key means nothing then.
pub struct StatusStream {
    /// Or why there is no stream. Without a reason, nobody expects one.
    lines: Result<Arc<LineQueue>, Option<String>>,
    line_limit: Option<usize>,
}

/// Where a [`StatusStream`] leads.
///
/// Finding out what is behind a stream can take as long as its disk or terminal
/// wants. After that, nothing makes the caller wait.
pub struct StatusTarget {
    file: Result<File, String>,
    line_limit: Option<usize>,
}

impl StatusTarget {
    pub fn stdout() -> Self {
        Self::duplicate(&io::stdout())
    }

    pub fn stderr() -> Self {
        Self::duplicate(&io::stderr())
    }

    #[cfg(unix)]
    fn duplicate(stream: &impl std::os::fd::AsFd) -> Self {
        Self::of(stream.as_fd().try_clone_to_owned().map(File::from))
    }

    #[cfg(windows)]
    fn duplicate(stream: &impl std::os::windows::io::AsHandle) -> Self {
        Self::of(stream.as_handle().try_clone_to_owned().map(File::from))
    }

    fn of(file: io::Result<File>) -> Self {
        Self {
            line_limit: file.as_ref().ok().and_then(atomic_line_limit),
            file: file.map_err(|error| error.to_string()),
        }
    }

    /// For a stream about which the system did not answer in time.
    pub fn stalled() -> Self {
        Self {
            file: Err("it does not answer".into()),
            line_limit: None,
        }
    }

    pub fn start(self) -> StatusStream {
        let (stream, write) = self.prepare();
        if stream.lines.is_ok()
            && let Err(error) = thread::Builder::new()
                .name("status-output".into())
                .spawn(write)
        {
            return StatusStream::unavailable(error);
        }
        stream
    }

    /// For a caller already on a dedicated thread. Send the stream to the
    /// producer and run the writer here. It returns on close or when the
    /// last copy of the stream is dropped.
    pub fn prepare(self) -> (StatusStream, impl FnOnce()) {
        let limits = Limits {
            lines: MAX_WAITING_LINES,
            bytes: MAX_WAITING_BYTES,
        };
        let mut writer = None;
        let lines = self.file.map(|file| {
            let destination = Destination {
                file,
                left_out: 0,
                is_stalled: false,
            };
            let (queue, write) = LineQueue::prepare(limits, destination);
            writer = Some(write);
            Arc::new(queue)
        });
        let stream = StatusStream {
            lines: lines.map_err(Some),
            line_limit: self.line_limit,
        };
        (stream, move || {
            if let Some(write) = writer {
                write();
            }
        })
    }
}

impl StatusStream {
    /// Waits until the system tells what kind of file this is.
    pub fn new(file: File) -> Self {
        StatusTarget::of(Ok(file)).start()
    }

    /// The caller expected a stream but could not start its writer.
    pub fn unavailable(error: io::Error) -> Self {
        Self {
            lines: Err(Some(format!("could not start the output thread: {error}"))),
            line_limit: None,
        }
    }

    /// A stream that drops everything.
    pub fn disabled() -> Self {
        Self {
            lines: Err(None),
            line_limit: None,
        }
    }

    /// Sends an event as one line, shortened if it is too long for the stream or
    /// for what is left of the room for waiting lines. `label` is empty or the
    /// first part of its `message`, as for [`shorten`].
    pub(super) fn send_json(
        &self,
        event: &impl Serialize,
        label: &str,
        written: Option<OnWritten>,
    ) {
        let Ok(lines) = &self.lines else {
            return;
        };
        let line = json::line(event);
        // Only the writer thread changes the room meanwhile, and it makes more.
        let room = lines.room();
        let limit = self.line_limit.unwrap_or(usize::MAX).min(room);
        // The line end is written too. Without room for an outcome, the whole line
        // ends the stream, so that `close` tells of the loss.
        if line.len() < limit || room < LEAST_ROOM {
            self.send_text_with(line, written);
        } else {
            let short = shorten(&json::fields(event), label, limit.saturating_sub(1));
            self.send_text(short);
        }
    }

    /// Sends one or more lines without the last line end.
    pub(super) fn send_text(&self, text: String) {
        self.send_text_with(text, None);
    }

    pub(super) fn send_text_with(&self, mut text: String, written: Option<OnWritten>) {
        text.push('\n');
        if let Ok(lines) = &self.lines {
            // The session goes on without a reader. `close` reports it.
            let _ = lines.offer_with(text.into_bytes(), written);
        }
    }

    pub(super) fn send_extra(&self, mut line: String) {
        line.push('\n');
        if let Ok(lines) = &self.lines {
            lines.offer_extra(line.into_bytes());
        }
    }

    pub(super) fn leave_out(&self, count: u64) {
        if let Ok(lines) = &self.lines {
            lines.leave_out(count);
        }
    }

    /// Waits at most `timeout` until the reader has got every line that must not
    /// be left out, and returns whether that is so. Without a stream that anybody
    /// expects, nothing is missing.
    pub(super) fn wait(&self, timeout: Duration) -> bool {
        match &self.lines {
            Ok(lines) => lines.wait(timeout),
            Err(reason) => reason.is_none(),
        }
    }

    /// The same stream for another thread. Closing one of them closes both.
    pub(super) fn share(&self) -> Self {
        Self {
            lines: self.lines.clone(),
            line_limit: self.line_limit,
        }
    }

    /// Tells what the reader has not got, or nothing if that is not so. Extra
    /// lines do not count.
    pub fn close(self) -> Option<String> {
        match self.lines {
            Ok(lines) => lines.close(CLOSE_TIMEOUT).loss(),
            Err(reason) => reason.map(|reason| format!("nothing was shown: {reason}")),
        }
    }
}

struct Destination {
    file: File,
    left_out: u64,
    /// The last extra line found no room, however long it waited.
    is_stalled: bool,
}

impl Destination {
    /// How long an extra line waits for a reader that was in time until now.
    /// The queue has more time than this when it is closed.
    const PATIENCE: Duration = Duration::from_millis(100);

    fn tell_left_out(&mut self) -> io::Result<()> {
        match mem::take(&mut self.left_out) {
            0 => Ok(()),
            lines => write(&mut self.file, (left_out(lines) + "\n").as_bytes()),
        }
    }

    fn waits_for_room(&mut self, bytes: usize) -> bool {
        let started = Instant::now();
        loop {
            if has_spare_room(&self.file, bytes) {
                self.is_stalled = false;
                return true;
            }
            if self.is_stalled || started.elapsed() >= Self::PATIENCE {
                self.is_stalled = true;
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Sink for Destination {
    #[cfg(unix)]
    fn start(&mut self) {
        // A terminal with `stty tostop` would suspend a recorder in the
        // background, and with it the recording.
        // SAFETY: The set is valid after `sigemptyset`, and only this thread
        // changes its mask.
        unsafe {
            let mut signals = mem::zeroed();
            libc::sigemptyset(&mut signals);
            libc::sigaddset(&mut signals, libc::SIGTTOU);
            libc::pthread_sigmask(libc::SIG_BLOCK, &signals, std::ptr::null_mut());
        }
    }

    fn write_line(&mut self, line: &[u8]) -> io::Result<()> {
        self.tell_left_out()?;
        write(&mut self.file, line)
    }

    fn write_extra(&mut self, line: &[u8], is_late: bool) -> io::Result<()> {
        // The note about missing lines takes room as well.
        const NOTE: usize = 64;
        if is_late || !self.waits_for_room(line.len() + NOTE) {
            self.left_out += 1;
            return Ok(());
        }
        self.write_line(line)
    }

    fn leave_out(&mut self, lines: u64) {
        self.left_out += lines;
    }

    fn finish(&mut self) -> io::Result<()> {
        self.tell_left_out()
    }
}

/// Whether the reader is so far in time that something unimportant can be
/// written without waiting.
///
/// A pipe keeps half of its pages for the lines that matter. They then arrive
/// even if the reader begins after the end of the process. A page is not always
/// full, so a quarter of the bytes can take the other half.
#[cfg(unix)]
fn has_spare_room(file: &File, bytes: usize) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    #[cfg(target_os = "linux")]
    if let Ok(capacity) = rustix::pipe::fcntl_getpipe_size(file)
        && let Ok(unread) = rustix::io::ioctl_fionread(file)
        && unread.saturating_add(bytes as u64) > capacity as u64 / 4
    {
        return false;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = bytes;
    let mut writable = [PollFd::new(file, PollFlags::OUT)];
    // After an error, writing gives a better answer.
    !matches!(poll(&mut writable, Some(&Timespec::default())), Ok(0))
}

#[cfg(not(unix))]
fn has_spare_room(_: &File, _: usize) -> bool {
    true
}

/// The longest line, with its end, that is never split. Regular files and
/// terminals have no limit.
#[cfg(unix)]
fn atomic_line_limit(file: &File) -> Option<usize> {
    use rustix::{net::sockopt, pipe::PIPE_BUF};
    use std::os::unix::fs::FileTypeExt;

    let kind = file.metadata().ok()?.file_type();
    if kind.is_fifo() {
        Some(PIPE_BUF)
    } else if kind.is_socket() {
        // A small part of the buffer, such as that of a service manager.
        let buffer = sockopt::socket_send_buffer_size(file).ok()?;
        Some(PIPE_BUF.min(buffer / 4))
    } else {
        None
    }
}

#[cfg(not(unix))]
fn atomic_line_limit(_: &File) -> Option<usize> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::io::{Read, Seek};

    /// A regular file takes lines of any length, but the queue does not.
    #[test]
    fn a_final_event_of_any_length_reaches_a_file() {
        let paths = vec!["x".repeat(2048); 8192];
        for before in [0, 1] {
            let mut file = tempfile::tempfile().unwrap();
            let stream = StatusStream::new(file.try_clone().unwrap());
            for _ in 0..before {
                stream.send_text("y".repeat(MAX_WAITING_BYTES - 5000));
            }
            let summary = json!({"accepted": 8192, "saved_valid": 8192});
            let event = json!({"event": "finished", "event_version": 2, "code": "ok",
                "severity": "info", "exit_code": 0, "artifact_paths": paths, "summary": summary});
            stream.send_json(&event, "", None);
            // A slow disk is not what is tested here.
            assert!(stream.wait(Duration::from_secs(60)));
            assert_eq!(stream.close(), None);

            let mut text = String::new();
            file.rewind().unwrap();
            file.read_to_string(&mut text).unwrap();
            let last: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
            assert_eq!(last["exit_code"], 0);
            assert_eq!(last["summary"], summary);
            assert_eq!(last["details_omitted"], true);
            assert_eq!(last["artifact_paths"], Value::Null);
        }
    }

    /// Better no last event than one without its outcome.
    #[cfg(unix)]
    #[test]
    fn a_queue_without_room_for_the_outcome_is_full() {
        let (mut reader, writer) = io::pipe().unwrap();
        let stream = StatusStream::new(std::os::fd::OwnedFd::from(writer).into());
        // The pipe takes only a part, so all of it still counts as waiting.
        stream.send_text("y".repeat(MAX_WAITING_BYTES - 101));
        let event = json!({"event": "finished", "event_version": 2, "command_version": 1,
            "code": "ok", "severity": "info", "exit_code": 0, "run_directory": "/data/run"});
        stream.send_json(&event, "", None);
        let reading = thread::spawn(move || {
            let mut text = String::new();
            reader.read_to_string(&mut text).unwrap();
            text
        });
        stream.wait(Duration::from_secs(60));
        let loss = stream.close().unwrap();
        assert!(loss.contains("1 of 2 messages"), "{loss}");
        assert!(!reading.join().unwrap().contains("finished"));
    }
}
