use super::MAX_LINE_BYTES;
use crate::{
    Event, EventBody, HostNanos, RecordingSummary,
    json::{self, Fields},
    style::one_line,
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    fmt,
    io::{self, BufRead, Read},
    num::NonZeroU64,
};

/// Reads `runtime.jsonl` line by line.
///
/// A damaged line and an unknown event are reported in their place and reading
/// goes on. After a damaged line the end of the session is unknown, because the
/// line can have said anything. Reading ends early only if the input fails, if
/// it is larger than [`ReadLimits::total_bytes`], or if its first two events
/// have the same other version than [`Event::VERSION`], because then the whole
/// log was written by another recorder version. A single one can be a damaged
/// line.
///
/// A line with half of a surrogate pair, such as `\udcff`, counts as damaged.
/// The Python recorder writes one for a path that is not UTF-8, and a Rust
/// string cannot hold it. A line with a repeated key counts as damaged too,
/// because its two values can contradict each other.
///
/// After the last line, [`session_end`](Self::session_end) tells how the
/// session ended.
pub struct LogReader<R> {
    input: R,
    limits: ReadLimits,
    lines: u64,
    bytes: u64,
    position: Position,
    version: LogVersion,
    session: Session,
}

#[derive(Clone, Copy, PartialEq)]
enum Position {
    Reading,
    End,
    /// The input ended inside a line.
    Truncated,
    /// Reading was given up before the end of the input.
    Abandoned,
}

/// The recorder version that wrote the log, as far as its events tell.
enum LogVersion {
    NoEvent,
    /// The last event has this version, or none.
    Other(Option<Value>),
    Supported,
}

impl LogVersion {
    /// Takes note of an event of another version. Returns true if the event
    /// before it had the same one. One event alone can be a damaged line.
    fn is_confirmed_by(&mut self, found: &Option<Value>) -> bool {
        match self {
            Self::Supported => false,
            Self::Other(last) if last == found => true,
            Self::NoEvent | Self::Other(_) => {
                *self = Self::Other(found.clone());
                false
            }
        }
    }
}

/// What the lines so far say about the session.
#[derive(Clone, Copy)]
enum Session {
    /// There was no line yet.
    Empty,
    Running,
    /// The last line was `shutdown-complete`.
    Stopped(RecordingSummary),
    /// The lines are not those of one whole session.
    Unclear(UnknownEnd),
}

/// What a line says about the session.
enum Sign<'a> {
    Event(&'a EventBody),
    /// An intact event that this version does not know.
    UnknownEvent,
    /// Nobody knows what the line said. It can have been a loss, a fault or the
    /// start of another session.
    Unreadable,
}

impl Session {
    fn after(self, sign: Sign, line: u64) -> Self {
        match (self, sign) {
            (Self::Unclear(_), _) => self,
            (Self::Stopped(_), _) => Self::Unclear(UnknownEnd::LinesAfterShutdown),
            (_, Sign::Unreadable) => Self::Unclear(UnknownEnd::Unreadable { line }),
            (Self::Empty, Sign::Event(EventBody::SessionStart(_))) => Self::Running,
            (Self::Empty, _) => Self::Unclear(UnknownEnd::NoStart),
            (Self::Running, Sign::Event(EventBody::SessionStart(_))) => {
                Self::Unclear(UnknownEnd::SeveralStarts)
            }
            (Self::Running, Sign::Event(EventBody::ShutdownComplete(shutdown))) => {
                Self::Stopped(shutdown.summary)
            }
            (Self::Running, _) => Self::Running,
        }
    }
}

/// Bounds the memory and the time for reading a log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadLimits {
    /// Including the line end.
    pub line_bytes: u64,
    pub total_bytes: u64,
}

impl Default for ReadLimits {
    fn default() -> Self {
        Self {
            line_bytes: MAX_LINE_BYTES as u64,
            total_bytes: 64 * 1024 * 1024,
        }
    }
}

/// One line of a log.
#[derive(Debug)]
pub struct Entry {
    /// Counted from 1.
    pub line: u64,
    pub content: Result<Record, LineProblem>,
}

/// An event as it was read.
#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    pub name: String,
    pub monotonic_ns: HostNanos,
    pub acquisition_index: NonZeroU64,
    pub configuration_revision: u64,
    pub body: Decoded,
    /// Every key of the line, also those that this version does not know.
    pub fields: serde_json::Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Decoded {
    Event(EventBody),
    /// This version knows no event of that name.
    Unknown,
    /// The facts of a known event are missing or wrong. The reason is one
    /// line without control characters.
    Invalid(String),
}

/// Why a line holds no event.
#[derive(Debug)]
pub enum LineProblem {
    /// The last line has no line end, so writing it was interrupted.
    Truncated,
    /// The line is longer than this and was skipped.
    TooLong {
        limit: u64,
    },
    /// The reason is one line without control characters.
    Malformed(String),
    /// The version that was found, or nothing if there is none.
    UnsupportedVersion(Option<Value>),
    /// The log is longer than this and the rest was not read.
    LogTooLong {
        limit: u64,
    },
    Read(io::Error),
}

impl fmt::Display for LineProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("the line is truncated (missing final newline)"),
            Self::TooLong { limit } => write!(f, "the line is longer than {limit} bytes"),
            Self::Malformed(reason) => write!(f, "not a session event: {reason}"),
            Self::UnsupportedVersion(Some(found)) => write!(
                f,
                "unsupported event_version {}, this version reads {}",
                one_line(&found.to_string()),
                Event::VERSION
            ),
            Self::UnsupportedVersion(None) => write!(
                f,
                "unsupported event without event_version, this version reads {}",
                Event::VERSION
            ),
            Self::LogTooLong { limit } => {
                write!(
                    f,
                    "the log is longer than {limit} bytes, the rest is not read"
                )
            }
            Self::Read(error) => {
                write!(f, "cannot read the log: {}", one_line(&error.to_string()))
            }
        }
    }
}

/// How a session ended, as far as its log can prove.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionEnd {
    /// The log has one session from `session-start` in the first line to
    /// `shutdown-complete` in the last, and every line between them is intact.
    /// [`Decoded::Unknown`] events are intact. If damage changed only the name
    /// of an event, it looks like one of those, also if it was `session-start`.
    Stopped(RecordingSummary),
    Unknown(UnknownEnd),
}

/// Why a log does not prove how its session ended.
///
/// If the end of the log is cut off or was not read, that is the reason.
/// Otherwise it is the first one in the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnknownEnd {
    /// The first line is intact but not a `session-start` event.
    NoStart,
    /// This line, counted from 1, is damaged, too long or of another version,
    /// or its event is [`Decoded::Invalid`]. It comes before
    /// `shutdown-complete`, or it is where that event should be.
    Unreadable { line: u64 },
    /// There is a second `session-start` before the session ended.
    SeveralStarts,
    /// The log ends without a `shutdown-complete` event.
    NoShutdown,
    /// `shutdown-complete` is not the last line. It does not matter whether the
    /// lines after it can be read.
    LinesAfterShutdown,
    /// The last line was cut off.
    Truncated,
    /// The log was not read to its end.
    NotRead,
}

impl fmt::Display for UnknownEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self {
            Self::NoStart => "the log does not begin with the start of a session",
            Self::Unreadable { line } => {
                return write!(f, "line {line} of the log cannot be read");
            }
            Self::SeveralStarts => "a second session starts before the first one ended",
            Self::NoShutdown => "the log ends before the session does",
            Self::LinesAfterShutdown => "the log goes on after the end of the session",
            Self::Truncated => "the last line of the log is cut off",
            Self::NotRead => "the log was not read to its end",
        };
        f.write_str(reason)
    }
}

impl<R: BufRead> LogReader<R> {
    pub fn new(input: R) -> Self {
        Self::with_limits(input, ReadLimits::default())
    }

    pub fn with_limits(input: R, limits: ReadLimits) -> Self {
        Self {
            input,
            limits,
            lines: 0,
            bytes: 0,
            position: Position::Reading,
            version: LogVersion::NoEvent,
            session: Session::Empty,
        }
    }

    pub fn session_end(&self) -> SessionEnd {
        SessionEnd::Unknown(match (self.position, self.session) {
            (Position::Reading | Position::Abandoned, _) => UnknownEnd::NotRead,
            (Position::Truncated, _) => UnknownEnd::Truncated,
            (Position::End, Session::Stopped(summary)) => return SessionEnd::Stopped(summary),
            (Position::End, Session::Empty | Session::Running) => UnknownEnd::NoShutdown,
            (Position::End, Session::Unclear(reason)) => reason,
        })
    }

    /// Nothing at the end of the input.
    fn read_line(&mut self) -> Result<Option<Vec<u8>>, LineProblem> {
        let remaining = self.limits.total_bytes.saturating_sub(self.bytes);
        // One byte more than allowed tells a full line from one that is too long.
        let allowed = self.limits.line_bytes.min(remaining);
        let mut line = Vec::new();
        self.input
            .by_ref()
            .take(allowed.saturating_add(1))
            .read_until(b'\n', &mut line)
            .map_err(LineProblem::Read)?;
        self.bytes += line.len() as u64;
        if line.is_empty() {
            return Ok(None);
        }
        if line.len() as u64 <= allowed {
            return if line.ends_with(b"\n") {
                Ok(Some(line))
            } else {
                Err(LineProblem::Truncated)
            };
        }
        if !line.ends_with(b"\n") && self.bytes <= self.limits.total_bytes {
            self.skip_line()?;
        }
        if self.bytes > self.limits.total_bytes {
            return Err(LineProblem::LogTooLong {
                limit: self.limits.total_bytes,
            });
        }
        Err(LineProblem::TooLong {
            limit: self.limits.line_bytes,
        })
    }

    /// Reads up to the next line end without keeping the line.
    fn skip_line(&mut self) -> Result<(), LineProblem> {
        while self.bytes <= self.limits.total_bytes {
            let available = match self.input.fill_buf() {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                other => other.map_err(LineProblem::Read)?,
            };
            if available.is_empty() {
                return Err(LineProblem::Truncated);
            }
            // One byte more than allowed is enough to see that the log is too long.
            let allowed = (self.limits.total_bytes - self.bytes).saturating_add(1);
            let visible = usize::try_from(allowed)
                .map_or(available.len(), |allowed| allowed.min(available.len()));
            let available = &available[..visible];
            let end = available.iter().position(|&byte| byte == b'\n');
            let used = end.map_or(available.len(), |at| at + 1);
            self.input.consume(used);
            self.bytes += used as u64;
            if end.is_some() {
                break;
            }
        }
        Ok(())
    }

    fn parse(&mut self, line: &[u8]) -> Result<Record, LineProblem> {
        let malformed =
            |error: serde_json::Error| LineProblem::Malformed(one_line(&error.to_string()).into());
        let fields = json::object(line).map_err(malformed)?;
        if !matches!(fields.get("event"), Some(Value::String(_))) {
            return Err(LineProblem::Malformed("`event` is not a text".into()));
        }
        let version = fields.get("event_version");
        if version != Some(&Event::VERSION.into()) {
            return Err(LineProblem::UnsupportedVersion(version.cloned()));
        }
        self.version = LogVersion::Supported;
        Record::new(fields).map_err(malformed)
    }
}

impl Record {
    /// The event as the recorder emitted it, for a replay or an
    /// [`EventRenderer`](crate::EventRenderer).
    ///
    /// Nothing if [`body`](Self::body) is unknown or invalid. Keys that this
    /// version does not know are only in [`fields`](Self::fields).
    pub fn into_event(self) -> Option<Event> {
        let Decoded::Event(body) = self.body else {
            return None;
        };
        Some(Event {
            monotonic_ns: self.monotonic_ns,
            acquisition_index: self.acquisition_index,
            configuration_revision: self.configuration_revision,
            body,
        })
    }

    fn new(fields: Fields) -> Result<Self, serde_json::Error> {
        #[derive(Deserialize)]
        struct Common {
            event: String,
            monotonic_ns: HostNanos,
            acquisition_index: NonZeroU64,
            configuration_revision: u64,
        }
        let common = Common::deserialize(&fields)?;
        let body = match EventBody::from_fields(&common.event, &fields) {
            // Only a client that cannot take the whole event gets a shorter one.
            Some(_) if fields.contains_key("details_omitted") => {
                Decoded::Invalid("the event is not complete (details_omitted)".into())
            }
            Some(Ok(body)) => match json::confirm(&body, &fields) {
                Ok(()) => Decoded::Event(body),
                Err(reason) => Decoded::Invalid(one_line(&reason).into()),
            },
            Some(Err(error)) => Decoded::Invalid(one_line(&error.to_string()).into()),
            None => Decoded::Unknown,
        };
        Ok(Self {
            name: common.event,
            monotonic_ns: common.monotonic_ns,
            acquisition_index: common.acquisition_index,
            configuration_revision: common.configuration_revision,
            body,
            fields,
        })
    }
}

impl<R: BufRead> Iterator for LogReader<R> {
    type Item = Entry;

    fn next(&mut self) -> Option<Entry> {
        if self.position != Position::Reading {
            return None;
        }
        let content = match self.read_line() {
            Ok(None) => {
                self.position = Position::End;
                return None;
            }
            Ok(Some(line)) => self.parse(&line),
            Err(problem) => {
                match problem {
                    LineProblem::Truncated => self.position = Position::Truncated,
                    LineProblem::LogTooLong { .. } | LineProblem::Read(_) => {
                        self.position = Position::Abandoned;
                    }
                    _ => {}
                }
                Err(problem)
            }
        };
        if let Err(LineProblem::UnsupportedVersion(found)) = &content
            && self.version.is_confirmed_by(found)
        {
            // The event before has already told the version.
            self.position = Position::Abandoned;
            return None;
        }
        self.lines += 1;
        let sign = match content.as_ref().map(|record| &record.body) {
            Ok(Decoded::Event(body)) => Sign::Event(body),
            Ok(Decoded::Unknown) => Sign::UnknownEvent,
            Ok(Decoded::Invalid(_)) | Err(_) => Sign::Unreadable,
        };
        self.session = self.session.after(sign, self.lines);
        Some(Entry {
            line: self.lines,
            content,
        })
    }
}
