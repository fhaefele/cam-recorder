use super::{
    MAX_LINE_BYTES, RecordingResult,
    session::{Conflict, Session, SessionEnd, UnknownEnd},
};
use crate::{
    Event, EventBody, HostNanos,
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
    /// The session has too many recordings and is not followed any more.
    is_full: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Position {
    Reading,
    End,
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

/// Bounds the memory for reading a log, and its length if that is wanted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadLimits {
    /// Including the line end.
    pub line_bytes: u64,
    /// No limit by default, because the recorder has none either.
    pub total_bytes: u64,
    /// About how much is remembered of all recordings together. By default, it is
    /// enough for more than 100,000.
    pub session_bytes: usize,
}

impl Default for ReadLimits {
    fn default() -> Self {
        Self {
            line_bytes: MAX_LINE_BYTES as u64,
            total_bytes: u64::MAX,
            session_bytes: 64 * 1024 * 1024,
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
    /// The facts of a known event are missing or wrong, or the event says
    /// itself that some were left out. The reason is one line without control
    /// characters.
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
            session: Session::default(),
            is_full: false,
        }
    }

    pub fn session_end(&self) -> SessionEnd {
        match self.position {
            Position::Reading | Position::Abandoned => SessionEnd::Unknown(UnknownEnd::NotRead),
            Position::End if self.is_full => SessionEnd::Unknown(UnknownEnd::TooManyRecordings),
            Position::End => self.session.end(),
        }
    }

    /// Whether the lines read so far form a consistent prefix of an ongoing
    /// session. This can be checked at a request before the log has ended.
    /// Missing, damaged or contradictory evidence and exhausted limits preclude it.
    pub fn is_consistent_so_far(&self) -> bool {
        self.position == Position::Reading
            && !self.is_full
            && matches!(
                self.session.end(),
                SessionEnd::Unknown(UnknownEnd::NoShutdown)
            )
    }

    /// What the line that was read last says against the lines before it, also if
    /// it is not the first such line. [`session_end`](Self::session_end) only names
    /// the first one.
    pub fn conflict(&self) -> Option<Conflict> {
        self.session.conflict().filter(|_| !self.is_full)
    }

    /// Every recording that the lines so far are about, by its reserved path, and
    /// what they prove about it. Nothing if they tell no result.
    pub fn recordings(&self) -> Vec<(&str, Option<RecordingResult>)> {
        self.session.recordings()
    }

    /// Why the session was no success, as far as its events say so themselves:
    ///
    /// - `failure` or `recovery-failed`
    /// - `cleanup-failure`, except for the terminal
    /// - a fault, a lost frame or a recovery, until a later `recovery-complete` or
    ///   until the operator cancels the recovery
    /// - a stop because a recording or the log could not be written, or an end of
    ///   the capture for that reason
    /// - `shutdown-complete` with Frame Triggers that did not certainly stop, an
    ///   acknowledgement output that is not low, or outstanding segments. Both
    ///   states may only be unknown if no camera was opened.
    ///
    /// The recordings are not looked at. Their results are in the summary.
    pub fn reported_trouble(&self) -> Option<&str> {
        let trouble = self.session.reported_trouble()?;
        Some(&trouble.reason)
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

fn malformed(error: serde_json::Error) -> LineProblem {
    LineProblem::Malformed(one_line(&error.to_string()).into())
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

    /// What a reader gets from the line of this event.
    pub(super) fn written(event: &Event) -> Result<Self, LineProblem> {
        Self::new(json::fields(&event.encoded())).map_err(malformed)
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
        // Only a client that cannot take the whole event gets a shorter one.
        let body = if fields.contains_key("details_omitted") {
            Decoded::Invalid("the event is not complete (details_omitted)".into())
        } else {
            match EventBody::from_fields(&common.event, &fields) {
                Some(Ok(body)) => match json::confirm(&body, &fields) {
                    Ok(()) => Decoded::Event(body),
                    Err(reason) => Decoded::Invalid(one_line(&reason).into()),
                },
                Some(Err(error)) => Decoded::Invalid(one_line(&error.to_string()).into()),
                None => Decoded::Unknown,
            }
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
                    LineProblem::Truncated => self.position = Position::End,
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
        let entry = Entry {
            line: self.lines,
            content,
        };
        self.is_full |= self.session.held_bytes() > self.limits.session_bytes;
        if !self.is_full {
            self.session.observe_entry(&entry);
        }
        Some(entry)
    }
}
