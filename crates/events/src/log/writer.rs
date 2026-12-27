use super::MAX_LINE_BYTES;
use crate::{
    Event, EventBody, FrameLoss,
    json::{MAX_DEPTH, is_too_deep},
    queue::{Limits, LineQueue, Sink, Stop},
    style::one_line,
};
use std::{fmt, fs::File, io, io::Write, sync::Arc, time::Duration};

/// Events that wait for a slow disk. At a few kilobytes per second this covers
/// a stall of many minutes.
const MAX_WAITING_BYTES: usize = 8 * 1024 * 1024;

/// The append-only `runtime.jsonl` of a recording session.
///
/// # Threads
///
/// [`append`](Self::append) turns the event into its line on the calling
/// thread and hands the line to a writer thread. Only the writer thread touches
/// the file, so a slow, hanging or full disk never delays the caller. The lines
/// that wait for the disk are limited to 8 MiB.
///
/// # Order
///
/// The lines are in the order of the calls to `append`. Threads that need a
/// certain order between their events have to agree on it before they call. The
/// event time is taken by the caller, so times of different threads can be
/// slightly out of order.
///
/// A reader checks some of the order, see
/// [`SessionEnd::Stopped`](super::SessionEnd::Stopped): an accepted request
/// comes before every other event of its recording, and no event of an
/// acquisition comes after the `recovery-restarting` that ends it.
///
/// # Failures
///
/// The first event that cannot be stored ends the log. The file then holds an
/// unbroken beginning of the session, at most followed by the first part of one
/// line. No later event is written, because a log with a hole would look
/// complete. The file has no `shutdown-complete` event then, and a reader
/// reports that the outcome is unknown.
///
/// `append` returning `Ok` means that the event is queued. A write error is
/// reported by the next `append`, by [`failure`](Self::failure) and by
/// [`close`](Self::close), which also counts the lost events. A session that
/// may be quiet for a while has to ask `failure`.
///
/// # Durability
///
/// Each line is given to the operating system with one write as soon as the
/// disk accepts it. From then on it survives the end of the process, also a
/// crash. It survives a power failure only after `close` reported
/// [`synced`](LogReport::synced). Syncing every event would make the file
/// system flush the recordings as well and slow them down.
///
/// The log syncs the file but not its name. Whoever creates the file has to
/// sync its directory, or a power failure can remove the whole file.
///
/// Only `close` waits for the queued events. If the log is dropped without it,
/// the writer thread still writes and syncs them, but nobody waits for that or
/// learns of a failure, and the end of the process loses the rest.
pub struct SessionLog {
    lines: LineQueue,
}

/// The file behind a [`SessionLog`].
pub trait LogStorage: Send + 'static {
    /// Appends all bytes, which are one line.
    fn append(&mut self, line: &[u8]) -> io::Result<()>;

    /// Makes everything that was appended survive a power failure.
    fn sync(&mut self) -> io::Result<()>;
}

impl LogStorage for File {
    fn append(&mut self, line: &[u8]) -> io::Result<()> {
        self.write_all(line)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.sync_data()
    }
}

struct Storage<S>(S);

impl<S: LogStorage> Sink for Storage<S> {
    fn write_line(&mut self, line: &[u8]) -> io::Result<()> {
        self.0.append(line)
    }

    fn finish(&mut self) -> io::Result<()> {
        self.0.sync()
    }
}

/// Why the log ends before the session does.
#[derive(Clone, Debug)]
pub enum LogFailure {
    Write(Arc<io::Error>),
    /// The system took every line but could not bring all of them to the disk.
    Sync(Arc<io::Error>),
    /// The disk was too slow and the events waiting for it reached the limit.
    TooSlow,
    /// The time for closing ran out before the last events were written and
    /// synced.
    Unfinished,
    /// An event is larger than a line may be, or nested deeper than the reader
    /// takes it.
    EventTooLarge,
}

impl fmt::Display for LogFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Write(error) => {
                let error = error.to_string();
                write!(f, "cannot write the session log: {}", one_line(&error))
            }
            Self::Sync(error) => {
                let error = error.to_string();
                write!(f, "cannot sync the session log: {}", one_line(&error))
            }
            Self::TooSlow => f.write_str("the disk is too slow for the session log"),
            Self::Unfinished => f.write_str("the disk did not finish the session log in time"),
            Self::EventTooLarge => write!(
                f,
                "a session event has more than {MAX_LINE_BYTES} bytes or {MAX_DEPTH} levels, \
                 so no reader would take it"
            ),
        }
    }
}

impl std::error::Error for LogFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Write(error) | Self::Sync(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<Stop> for LogFailure {
    fn from(stop: Stop) -> Self {
        match stop {
            Stop::Failed(error) => Self::Write(error),
            Stop::Full => Self::TooSlow,
            Stop::Refused => Self::EventTooLarge,
        }
    }
}

/// What became of the events of a session.
#[derive(Clone, Debug)]
pub struct LogReport {
    /// Events that the system accepted completely. After a failed sync some of
    /// them may still be missing in the file.
    pub written: u64,
    /// Events that were appended and not written.
    pub lost: u64,
    /// Absent only if every event was written and synced.
    pub failure: Option<LogFailure>,
    /// Every event was written and synced, so the content of the file survives
    /// a power failure. This says nothing about the name of the file, see
    /// [`SessionLog`].
    pub synced: bool,
}

impl SessionLog {
    /// Starts a log in a new, empty file.
    ///
    /// Open the file with `create_new` and `append`, so that the log neither
    /// replaces nor changes anything.
    pub fn start(file: impl LogStorage) -> io::Result<Self> {
        let limits = Limits {
            lines: usize::MAX,
            bytes: MAX_WAITING_BYTES,
        };
        Ok(Self {
            lines: LineQueue::start("session-log", limits, Storage(file))?,
        })
    }

    pub fn append(&self, event: &Event) -> Result<(), LogFailure> {
        match line(event) {
            Some(line) => Ok(self.lines.offer(line)?),
            None => Err(self.lines.refuse().into()),
        }
    }

    /// The failure that ended the log, if there was one.
    pub fn failure(&self) -> Option<LogFailure> {
        self.lines.stop().map(LogFailure::from)
    }

    /// Writes and syncs the rest, for at most `timeout`.
    ///
    /// If the disk hangs for longer, the report says
    /// [`Unfinished`](LogFailure::Unfinished), or why the log ended before, and
    /// the writer thread is left behind. Until the process ends it may still append the events that the
    /// report counts as lost, and even complete the file. The file is therefore
    /// better evidence than the report.
    pub fn close(self, timeout: Duration) -> LogReport {
        let closed = self.lines.close(timeout);
        let failure = match (closed.stop, closed.finished) {
            (Some(stop), _) => Some(stop.into()),
            (None, Some(Ok(()))) => None,
            (None, Some(Err(error))) => Some(LogFailure::Sync(error)),
            (None, None) => Some(LogFailure::Unfinished),
        };
        LogReport {
            written: closed.written,
            lost: closed.offered - closed.written,
            synced: failure.is_none(),
            failure,
        }
    }
}

/// The complete line, or nothing if the event cannot be made to fit.
fn line(event: &Event) -> Option<Vec<u8>> {
    let json = event.to_json();
    if is_too_deep(json.as_bytes()) {
        return None;
    }
    let json = if json.len() < MAX_LINE_BYTES {
        json
    } else {
        with_fewer_losses(event)?
    };
    let mut line = json.into_bytes();
    line.push(b'\n');
    Some(line)
}

/// A camera that lost thousands of frames describes every one of them. The
/// first ones and the number of the others are enough evidence.
fn with_fewer_losses(event: &Event) -> Option<String> {
    let mut event = event.clone();
    loop {
        let EventBody::FrameLoss(FrameLoss::SegmentSummary(summary)) = &mut event.body else {
            return None;
        };
        if summary.losses.is_empty() {
            return None;
        }
        let kept = summary.losses.len() / 2;
        let removed = (summary.losses.len() - kept) as u64;
        summary.losses_omitted = summary.losses_omitted.checked_add(removed)?;
        summary.losses.truncate(kept);
        let json = event.to_json();
        if json.len() < MAX_LINE_BYTES {
            return Some(json);
        }
    }
}
