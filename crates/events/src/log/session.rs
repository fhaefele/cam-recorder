use super::{
    RecordingResult,
    reader::{Decoded, Entry, LineProblem, Record},
    run::Run,
    trouble::Trouble,
};
use crate::{Event, EventBody, HostNanos, RecordingSummary};
use std::{fmt, num::NonZeroU64};

/// How a session ended, as far as its log can prove.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionEnd {
    /// The log has one whole session, and the summary has the counts that follow
    /// from its events:
    ///
    /// - `session-start` is the first line and `shutdown-complete` the last.
    ///   Every line between them is intact.
    /// - No event contradicts another, comes before one that is its cause, or is
    ///   of another run, of another acquisition or of other settings.
    ///   [`Decoded::Unknown`] events are only intact, because a later version can
    ///   add some.
    /// - A valid recording was accepted while the cameras ran, captured with all
    ///   cameras of the settings and all frames of the window that applied to
    ///   it, acknowledged, judged to be without loss and stored under the path
    ///   that was reserved for it. Its request is the first of these events and
    ///   its result the last. The others come once each, in any order.
    /// - The session stopped its cameras before it ended, if an event says that it
    ///   used any.
    /// - A recording that has no known file at its path counts as a publication
    ///   failure.
    ///
    /// An event that is damaged and still plausible stays unnoticed if nothing
    /// follows from it, such as a time or a counter for the operator.
    ///
    /// See [what a recorder has to write](crate#what-a-recorder-has-to-write).
    ///
    /// The session can say itself that something went wrong, or fail to prove
    /// that its cameras stopped, see
    /// [`LogReader::reported_trouble`](super::LogReader::reported_trouble).
    /// Only without that is it a success.
    Stopped(RecordingSummary),
    Unknown(UnknownEnd),
}

/// Why a log does not prove how its session ended.
///
/// If the log was not read to its end, that is the reason. Otherwise it is the
/// first one in the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnknownEnd {
    /// The first line is intact but not a `session-start` event.
    NoStart,
    /// This line, counted from 1, is damaged, too long or of another version,
    /// or its event is [`Decoded::Invalid`]. It comes before
    /// `shutdown-complete`, or it is where that event should be.
    Unreadable { line: u64 },
    /// This line, counted from 1, is intact but cannot be true together with
    /// the lines before it. Any of them can be the wrong one.
    Contradiction { line: u64, conflict: Conflict },
    /// There is a second `session-start` before the session ended.
    SeveralStarts,
    /// The log ends without a `shutdown-complete` event.
    NoShutdown,
    /// `shutdown-complete` is not the last line. It does not matter whether the
    /// lines after it can be read.
    LinesAfterShutdown,
    /// The last line was cut off, and nothing is wrong with the lines before it.
    Truncated,
    /// The log was not read to its end.
    NotRead,
    /// It has more recordings than [`ReadLimits`](super::ReadLimits) allows.
    TooManyRecordings,
}

impl fmt::Display for UnknownEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self {
            Self::NoStart => "the log does not begin with the start of a session",
            Self::Unreadable { line } => {
                return write!(f, "line {line} of the log cannot be read");
            }
            Self::Contradiction { line, conflict } => {
                return write!(f, "line {line} of the log {conflict}");
            }
            Self::SeveralStarts => "a second session starts before the first one ended",
            Self::NoShutdown => "the log ends before the session does",
            Self::LinesAfterShutdown => "the log goes on after the end of the session",
            Self::Truncated => "the last line of the log is cut off",
            Self::NotRead => "the log was not read to its end",
            Self::TooManyRecordings => "the log has more recordings than can be compared",
        };
        f.write_str(reason)
    }
}

/// What a line of a log says against the lines before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conflict {
    OlderThanStart,
    RunDirectory,
    ConfigurationPath,
    RunId,
    Acquisition,
    Revision,
    /// The settings cannot be read, contradict each other or have other cameras.
    Settings,
    /// The session or the recording was in a state in which this event cannot
    /// come, or not with these facts.
    Place,
    RepeatedAcceptance,
    NeverAccepted,
    Acceptance,
    RecordingPath,
    Verdict,
    /// The summary has another count than the events.
    Count {
        /// What is counted, in the singular.
        what: &'static str,
        summary: u64,
        events: u64,
    },
}

impl fmt::Display for Conflict {
    /// The end of a sentence about the line.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::OlderThanStart => "is older than the start of the session",
            Self::RunDirectory => "belongs to another run directory than the lines before it",
            Self::ConfigurationPath => "names another configuration file than the lines before it",
            Self::RunId => "has another run_id than the lines before it",
            Self::Acquisition => "has another acquisition index than the lines before it lead to",
            Self::Revision => "has other settings than the lines before it lead to",
            Self::Settings => "has settings that do not fit together or to the cameras before",
            Self::Place => "does not fit to what the lines before it tell",
            Self::RepeatedAcceptance => "accepts a recording that was already accepted",
            Self::NeverAccepted => "is about a recording that no line before it accepted",
            Self::Acceptance => {
                "has another acquisition index or settings revision than the accepted request"
            }
            Self::RecordingPath => "has a path that does not fit the accepted request",
            Self::Verdict => "contradicts what is known about the validity of the recording",
            Self::Count {
                what,
                summary,
                events,
            } => {
                let plural = if *summary == 1 { "" } else { "s" };
                return write!(
                    f,
                    "counts {summary} {what}{plural}, but the lines before it have {events}"
                );
            }
        })
    }
}

/// What a line says that every event has, and its own facts unless this version
/// does not know the event.
#[derive(Clone, Copy)]
pub(crate) struct Facts<'a> {
    pub monotonic_ns: HostNanos,
    pub acquisition_index: NonZeroU64,
    pub configuration_revision: u64,
    pub body: Option<&'a EventBody>,
}

pub(super) fn agree(same: bool, conflict: Conflict) -> Result<(), Conflict> {
    if same { Ok(()) } else { Err(conflict) }
}

impl<'a> Facts<'a> {
    fn of(entry: &'a Entry) -> Result<Self, UnknownEnd> {
        let damaged = UnknownEnd::Unreadable { line: entry.line };
        let record = match &entry.content {
            Ok(record) => record,
            Err(LineProblem::Truncated) => return Err(UnknownEnd::Truncated),
            Err(_) => return Err(damaged),
        };
        let body = match &record.body {
            Decoded::Event(body) => Some(body),
            Decoded::Unknown => None,
            Decoded::Invalid(_) => return Err(damaged),
        };
        Ok(Self {
            monotonic_ns: record.monotonic_ns,
            acquisition_index: record.acquisition_index,
            configuration_revision: record.configuration_revision,
            body,
        })
    }
}

/// Judges from the events of a session how it ended, for the reader of a log and
/// for the command that shows the session.
#[derive(Default)]
pub(crate) struct Session {
    run: Option<Box<Run>>,
    /// The first reason why the end is unknown.
    problem: Option<UnknownEnd>,
    /// The event with which it came up, if this version knows it.
    problem_event: Option<&'static str>,
    /// What the last line contradicts.
    conflict: Option<Conflict>,
}

impl Session {
    /// Takes the next event as the log tells it. Some values mean something else there,
    /// for example a time of 0, and the verdict must not depend on who reads them.
    pub(crate) fn observe_event(&mut self, line: u64, event: &Event) {
        let content = Record::written(event);
        self.observe_entry(&Entry { line, content });
    }

    pub(super) fn observe_entry(&mut self, entry: &Entry) {
        self.observe(entry.line, Facts::of(entry));
    }

    /// Takes the next event, or what is wrong with its line. The session is also
    /// followed after a problem, as far as possible.
    fn observe(&mut self, line: u64, facts: Result<Facts, UnknownEnd>) {
        let is_over = self.summary().is_some();
        let taken = facts.and_then(|facts| self.take(line, facts));
        self.conflict = match taken {
            Err(UnknownEnd::Contradiction { conflict, .. }) => Some(conflict),
            _ => None,
        };
        let judged = if is_over {
            Err(UnknownEnd::LinesAfterShutdown)
        } else {
            taken
        };
        if let (Err(problem), None) = (judged, self.problem) {
            self.problem = Some(problem);
            self.problem_event = facts.ok().and_then(|facts| Some(facts.body?.name()));
        }
    }

    fn take(&mut self, line: u64, facts: Facts) -> Result<(), UnknownEnd> {
        let judged = match (&mut self.run, facts.body) {
            (None, Some(EventBody::SessionStart(start))) => self
                .run
                .insert(Box::new(Run::new(facts, start)))
                .follow(facts),
            (None, _) => {
                // What follows counts all the same.
                let run = self.run.insert(Box::new(Run::without_start(facts)));
                let _ = run.observe(facts);
                return Err(UnknownEnd::NoStart);
            }
            (Some(_), Some(EventBody::SessionStart(_))) => return Err(UnknownEnd::SeveralStarts),
            (Some(run), _) => run.observe(facts),
        };
        judged.map_err(|conflict| UnknownEnd::Contradiction { line, conflict })
    }

    fn summary(&self) -> Option<RecordingSummary> {
        self.run.as_ref()?.summary
    }

    /// The judgement if no line follows.
    pub(crate) fn end(&self) -> SessionEnd {
        match (self.problem, self.summary()) {
            (Some(reason), _) => SessionEnd::Unknown(reason),
            (None, Some(summary)) => SessionEnd::Stopped(summary),
            (None, None) => SessionEnd::Unknown(UnknownEnd::NoShutdown),
        }
    }

    /// See [`LogReader::conflict`](super::LogReader::conflict).
    pub(super) fn conflict(&self) -> Option<Conflict> {
        self.conflict
    }

    pub(super) fn held_bytes(&self) -> usize {
        self.run.as_ref().map_or(0, |run| run.held_bytes())
    }

    /// The event that contradicts the others.
    pub(crate) fn problem_event(&self) -> Option<&'static str> {
        self.problem_event
    }

    /// See [`LogReader::reported_trouble`](super::LogReader::reported_trouble).
    pub(crate) fn reported_trouble(&self) -> Option<&Trouble> {
        self.run.as_ref()?.troubles.first()
    }

    /// Nothing if no `session-start` told it.
    pub(crate) fn run_directory(&self) -> Option<&str> {
        let run = self.run.as_ref()?;
        (!run.run_directory.is_empty()).then_some(&*run.run_directory)
    }

    /// What the events say about every accepted recording, in the order of the
    /// acceptance.
    pub(crate) fn recordings(&self) -> Vec<(&str, Option<RecordingResult>)> {
        let accepted = self.run.iter().flat_map(|run| run.accepted.values());
        let mut recordings: Vec<_> = accepted.collect();
        recordings.sort_unstable_by_key(|recording| recording.number);
        let known = recordings.into_iter();
        known
            .map(|recording| (recording.segment.event_id.as_str(), recording.result))
            .collect()
    }

    /// The counts that follow from the events, whatever a summary says.
    pub(crate) fn counts(&self) -> RecordingSummary {
        self.run
            .as_ref()
            .map(|run| run.counts())
            .unwrap_or_default()
    }
}
