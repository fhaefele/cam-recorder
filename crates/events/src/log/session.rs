use super::reader::{Decoded, Entry, Record};
use crate::{
    AcknowledgementPhase, ConfigurationApplied, Decision, EventBody, EventId, FrameLoss, HostNanos,
    PreviewReady, RecordingSummary, SegmentRef, SessionStart, Startup, Validity,
};
use std::{collections::HashMap, fmt, num::NonZeroU64, path::Path};

/// How a session ended, as far as its log can prove.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionEnd {
    /// The log has one whole session and nothing in it disagrees with the
    /// summary:
    ///
    /// - `session-start` is the first line and `shutdown-complete` the last.
    ///   Every line between them is intact and there is no second start.
    /// - Every event that names the run directory, the configuration file or
    ///   the run identifier names the same one. The recordings and the files
    ///   with the applied settings are in the run directory.
    /// - Every event has the index of the acquisition that was running, from 1
    ///   and one higher after every `recovery-restarting`. An acquisition has
    ///   at most one `startup`, and it comes before the first request.
    /// - No event is older than the start of the session, and none has a later
    ///   settings revision than `shutdown-complete`.
    /// - Every recording was accepted once, before any other event about it.
    ///   Those events repeat its acquisition index and settings revision.
    /// - The paths of all recordings begin with the same directory in the same
    ///   words, and no two have the same name. An incomplete recording has the
    ///   reserved path with `.incomplete` before the extension, which no
    ///   reserved path has. A capture is not valid if it has losses, if its
    ///   acknowledgement failed or if an integrity fault was found during it.
    /// - A finished recording has the path that was reserved for it and is
    ///   valid exactly if its capture was. No event changes that verdict, or
    ///   the result of a recording that has a file.
    /// - The summary has the counts that follow from the events. An accepted
    ///   recording without a result counts as a publication failure.
    ///
    /// [`Decoded::Unknown`] events are intact, because a later version can add
    /// some.
    ///
    /// Only what can change the outcome or the counts is compared. Other facts
    /// can contradict each other, such as the hashes of applied settings.
    ///
    /// Damage that leaves a plausible and consistent log cannot be found. A
    /// changed value that no other event repeats, such as a frame count or the
    /// text of a fault, stays unnoticed. So does an event that is missing or
    /// has another name if no other one depends on it. A `failure` is such an
    /// event, so this outcome does not prove that a session had no error.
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
    /// The last line was cut off.
    Truncated,
    /// The log was not read to its end.
    NotRead,
    /// More recordings were accepted than this program keeps in memory. No
    /// recorder writes that many.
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
            Self::TooManyRecordings => "the log accepts more recordings than can be checked",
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
    RepeatedStartup,
    RequestBeforeStartup,
    Revision,
    RepeatedAcceptance,
    NeverAccepted,
    Acceptance,
    RecordingPath,
    Verdict,
    /// Nothing before the line says whether the capture was valid.
    NoVerdict,
    Result,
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
            Self::RepeatedStartup => "starts an acquisition that was already running",
            Self::RequestBeforeStartup => "has a request from before the acquisition started",
            Self::Revision => "ends the session with older settings than a line before it has",
            Self::RepeatedAcceptance => "accepts a recording that was already accepted",
            Self::NeverAccepted => "is about a recording that no line before it accepted",
            Self::Acceptance => {
                "has another acquisition index or settings revision than the accepted request"
            }
            Self::RecordingPath => "has a path that does not fit the accepted request",
            Self::Verdict => "contradicts what is known about the validity of the recording",
            Self::NoVerdict => {
                "stores a recording, but no line before it says whether its capture was valid"
            }
            Self::Result => "changes the result of a recording that was already stored",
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

/// Judges from the lines of a log how its session ended.
///
/// The recorder writes many facts more than once. The end of a session is known
/// only if all of them agree, so that no single line has to be trusted.
#[derive(Default)]
pub(super) struct Session(State);

#[derive(Default)]
enum State {
    #[default]
    Empty,
    Running(Box<Run>),
    /// The last line was `shutdown-complete` and agrees with the others.
    Stopped(RecordingSummary),
    Unclear(UnknownEnd),
}

impl Session {
    pub(super) fn observe(&mut self, entry: &Entry) {
        let line = entry.line;
        let contradiction = |conflict| UnknownEnd::Contradiction { line, conflict };
        let intact = match &entry.content {
            Ok(record) if !matches!(record.body, Decoded::Invalid(_)) => Some(record),
            _ => None,
        };
        let next = match (&mut self.0, intact) {
            (State::Unclear(_), _) => return,
            (State::Stopped(_), _) => Err(UnknownEnd::LinesAfterShutdown),
            (_, None) => Err(UnknownEnd::Unreadable { line }),
            (State::Empty, Some(record)) => match &record.body {
                Decoded::Event(EventBody::SessionStart(start)) => Run::new(record, start)
                    .map(|run| State::Running(Box::new(run)))
                    .map_err(contradiction),
                _ => Err(UnknownEnd::NoStart),
            },
            (State::Running(run), Some(record)) => match &record.body {
                Decoded::Event(EventBody::SessionStart(_)) => Err(UnknownEnd::SeveralStarts),
                _ => match run.observe(record) {
                    Ok(None) if run.held_bytes > MAX_HELD_BYTES => {
                        Err(UnknownEnd::TooManyRecordings)
                    }
                    Ok(None) => return,
                    Ok(Some(summary)) => Ok(State::Stopped(summary)),
                    Err(conflict) => Err(contradiction(conflict)),
                },
            },
        };
        self.0 = next.unwrap_or_else(State::Unclear);
    }

    /// The judgement if no line follows.
    pub(super) fn end(&self) -> SessionEnd {
        match self.0 {
            State::Empty | State::Running(_) => SessionEnd::Unknown(UnknownEnd::NoShutdown),
            State::Stopped(summary) => SessionEnd::Stopped(summary),
            State::Unclear(reason) => SessionEnd::Unknown(reason),
        }
    }
}

/// The limit for what is remembered about all recordings of a log together. It
/// is enough for more than 100,000 with paths of usual length.
const MAX_HELD_BYTES: usize = 64 * 1024 * 1024;

/// What the lines so far say about a running session.
struct Run {
    started_ns: HostNanos,
    configuration_path: String,
    run_directory: String,
    /// From the first `startup`.
    run_id: Option<String>,
    acquisition: NonZeroU64,
    /// There was a `startup` in this acquisition.
    acquisition_started: bool,
    newest_revision: u64,
    rejected: u64,
    /// The directory of the recordings, exactly as the first one spells it.
    recordings_directory: Option<String>,
    accepted: HashMap<EventId, LoggedRecording>,
    /// About how much memory `accepted` needs.
    held_bytes: usize,
}

/// What a log says about one accepted recording, line by line.
///
/// [`LogReader::session_end`](crate::LogReader::session_end) stops at the first
/// line of a log that is wrong. This type judges a single recording also in a
/// log with other mistakes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoggedRecording {
    segment: SegmentRef,
    /// The acknowledgement failed or a fault was found during the capture.
    cannot_be_valid: bool,
    capture_valid: Option<bool>,
    result: Option<RecordingResult>,
}

/// How the recorder says that a recording ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordingResult {
    /// Stored under its reserved name, and nothing was lost.
    Valid,
    /// Stored under its reserved name with evidence against it.
    Invalid,
    /// The capture ended early and was stored as incomplete.
    Incomplete,
    /// It could not be stored.
    Failed,
}

fn agree(same: bool, conflict: Conflict) -> Result<(), Conflict> {
    if same { Ok(()) } else { Err(conflict) }
}

impl Run {
    fn new(record: &Record, start: &SessionStart) -> Result<Self, Conflict> {
        let mut run = Self {
            started_ns: record.monotonic_ns,
            configuration_path: start.configuration_path.clone(),
            run_directory: start.run_directory.clone(),
            run_id: None,
            acquisition: NonZeroU64::MIN,
            acquisition_started: false,
            newest_revision: 0,
            rejected: 0,
            recordings_directory: None,
            accepted: HashMap::new(),
            held_bytes: 0,
        };
        run.follow(record)?;
        Ok(run)
    }

    /// Takes the facts of an intact line, or tells what they contradict.
    /// Returns the confirmed summary of the last event.
    fn observe(&mut self, record: &Record) -> Result<Option<RecordingSummary>, Conflict> {
        self.follow(record)?;
        let Decoded::Event(body) = &record.body else {
            return Ok(None);
        };
        match body {
            EventBody::Startup(startup) => self.start_acquisition(startup)?,
            EventBody::PreviewReady(PreviewReady { run_directory, .. }) => {
                self.has_directory(run_directory)?;
            }
            EventBody::ConfigurationApplied(ConfigurationApplied { snapshot, .. }) => {
                self.contains(snapshot)?;
            }
            EventBody::RecoveryRestarting(restart) => {
                let next = self.acquisition.checked_add(1);
                agree(
                    next == Some(restart.next_acquisition_index),
                    Conflict::Acquisition,
                )?;
                self.acquisition = restart.next_acquisition_index;
                self.acquisition_started = false;
            }
            EventBody::Request(request) => {
                agree(self.acquisition_started, Conflict::RequestBeforeStartup)?;
                match &request.decision {
                    Decision::Accepted { segment, .. } => self.accept(segment)?,
                    Decision::Rejected { .. } => self.rejected += 1,
                }
            }
            EventBody::ShutdownComplete(shutdown) => {
                agree(
                    record.configuration_revision == self.newest_revision,
                    Conflict::Revision,
                )?;
                self.confirm(&shutdown.summary)?;
                return Ok(Some(shutdown.summary));
            }
            _ => {
                if let Some(segment) = body.segment() {
                    self.recording(segment)?.observe(body)?;
                }
            }
        }
        Ok(None)
    }

    /// The facts that every event has, also one of a later version.
    fn follow(&mut self, record: &Record) -> Result<(), Conflict> {
        agree(
            record.monotonic_ns >= self.started_ns,
            Conflict::OlderThanStart,
        )?;
        agree(
            record.acquisition_index == self.acquisition,
            Conflict::Acquisition,
        )?;
        self.newest_revision = self.newest_revision.max(record.configuration_revision);
        Ok(())
    }

    fn start_acquisition(&mut self, startup: &Startup) -> Result<(), Conflict> {
        self.has_directory(&startup.run_directory)?;
        self.contains(&startup.effective_configuration_path)?;
        agree(
            startup.configuration_path == self.configuration_path,
            Conflict::ConfigurationPath,
        )?;
        let run_id = self.run_id.get_or_insert_with(|| startup.run_id.clone());
        agree(*run_id == startup.run_id, Conflict::RunId)?;
        agree(!self.acquisition_started, Conflict::RepeatedStartup)?;
        self.acquisition_started = true;
        Ok(())
    }

    fn has_directory(&self, run_directory: &str) -> Result<(), Conflict> {
        agree(run_directory == self.run_directory, Conflict::RunDirectory)
    }

    /// Whether a file is in the run directory. Only the last part of the
    /// directory is compared, because the path before it can lead through
    /// symbolic links that are resolved in one event and not in the other.
    fn contains(&self, file: &str) -> Result<(), Conflict> {
        let directory = Path::new(file).parent().and_then(Path::file_name);
        let run_directory = Path::new(&self.run_directory).file_name();
        agree(directory == run_directory, Conflict::RunDirectory)
    }

    fn accept(&mut self, segment: &SegmentRef) -> Result<(), Conflict> {
        self.contains(segment.event_id.as_str())?;
        // The same directory in the same words and a name of its own mean a file
        // of its own. An incomplete recording has a name that no other can have.
        let (directory, _) = split(segment.event_id.as_str());
        let first = self
            .recordings_directory
            .get_or_insert_with(|| directory.to_owned());
        agree(first == directory, Conflict::RunDirectory)?;
        let is_usual = LoggedRecording::reserved_name(&segment.event_id).is_some();
        agree(is_usual, Conflict::RecordingPath)?;
        agree(
            segment.capture_acquisition_index == self.acquisition,
            Conflict::Acquisition,
        )?;
        let recording = LoggedRecording::new(segment.clone());
        // The path is in the key and in the value.
        self.held_bytes += 2 * segment.event_id.as_str().len() + size_of::<LoggedRecording>();
        let before = self.accepted.insert(segment.event_id.clone(), recording);
        agree(before.is_none(), Conflict::RepeatedAcceptance)
    }

    /// The accepted recording that another event is about.
    fn recording(&mut self, segment: &SegmentRef) -> Result<&mut LoggedRecording, Conflict> {
        self.accepted
            .get_mut(&segment.event_id)
            .ok_or(Conflict::NeverAccepted)
    }

    fn confirm(&self, summary: &RecordingSummary) -> Result<(), Conflict> {
        let results = |result: Option<RecordingResult>| {
            let same = self.accepted.values().filter(|one| one.result == result);
            same.count() as u64
        };
        let without_file = results(Some(RecordingResult::Failed)) + results(None);
        for (what, summary, events) in [
            (
                "valid recording",
                summary.saved_valid,
                results(Some(RecordingResult::Valid)),
            ),
            (
                "invalid recording",
                summary.saved_invalid,
                results(Some(RecordingResult::Invalid)),
            ),
            (
                "incomplete recording",
                summary.incomplete,
                results(Some(RecordingResult::Incomplete)),
            ),
            (
                "publication failure",
                summary.publication_failures,
                without_file,
            ),
            ("rejected request", summary.rejected, self.rejected),
        ] {
            agree(
                summary == events,
                Conflict::Count {
                    what,
                    summary,
                    events,
                },
            )?;
        }
        Ok(())
    }
}

impl LoggedRecording {
    pub fn new(segment: SegmentRef) -> Self {
        Self {
            segment,
            cannot_be_valid: false,
            capture_valid: None,
            result: None,
        }
    }

    /// The segment as it was accepted.
    pub fn segment(&self) -> &SegmentRef {
        &self.segment
    }

    /// The last result in the log. The recorder can try again after a failure.
    pub fn result(&self) -> Option<RecordingResult> {
        self.result
    }

    /// The name in the path of an accepted recording, or nothing if no recorder
    /// reserves such a name.
    pub fn reserved_name(id: &EventId) -> Option<&str> {
        let (_, name) = split(id.as_str());
        let is_usual = matches!(split_extension(name), (stem, ".h5") if !stem.is_empty())
            && !name.contains(INCOMPLETE)
            && !name.contains('\0');
        is_usual.then_some(name)
    }

    /// The path under which an incomplete recording is stored.
    pub fn incomplete_path(&self) -> String {
        let (stem, extension) = split_extension(self.segment.event_id.as_str());
        format!("{stem}{INCOMPLETE}{extension}")
    }

    /// Takes the facts of a later event about this recording, or tells what
    /// they contradict. A result counts even then. An event about no segment
    /// changes nothing.
    pub fn observe(&mut self, body: &EventBody) -> Result<(), Conflict> {
        let same = body
            .segment()
            .is_none_or(|segment| self.segment == *segment);
        agree(same, Conflict::Acceptance).and(self.take(body))
    }

    fn take(&mut self, body: &EventBody) -> Result<(), Conflict> {
        let reserved = self.segment.event_id.as_str();
        let is_incomplete = |path: &str| path == self.incomplete_path();
        match body {
            EventBody::Acknowledgement(acknowledgement) => {
                self.cannot_be_valid |= acknowledgement.failure.is_some()
                    || acknowledgement.repeated_failure
                    || acknowledgement.phase == AcknowledgementPhase::LowFailed;
                self.verdict_is_possible()?;
            }
            // One that is found after the verdict is about later frames.
            EventBody::IntegrityFault(_) if self.capture_valid.is_none() => {
                self.cannot_be_valid = true;
            }
            EventBody::FrameLoss(FrameLoss::SegmentSummary(summary)) => {
                let verdict = self.capture_valid.get_or_insert(summary.valid);
                agree(*verdict == summary.valid, Conflict::Verdict)?;
                let without_loss = summary.losses.is_empty() && summary.losses_omitted == 0;
                agree(without_loss || !summary.valid, Conflict::Verdict)?;
                self.cannot_be_valid |= summary.repeated_failure;
                self.verdict_is_possible()?;
            }
            EventBody::WriterStart(start) => {
                agree(start.path == reserved, Conflict::RecordingPath)?;
            }
            EventBody::WriterComplete(complete) => {
                let path = agree(complete.path == reserved, Conflict::RecordingPath);
                let valid = complete.validity == Validity::Valid;
                let verdict = match self.capture_valid {
                    None => Err(Conflict::NoVerdict),
                    Some(verdict) => agree(verdict == valid, Conflict::Verdict),
                };
                let settled = self.settle(if valid {
                    RecordingResult::Valid
                } else {
                    RecordingResult::Invalid
                });
                path.and(verdict).and(settled)?;
            }
            EventBody::WriterFailure(_) => self.settle(RecordingResult::Failed)?,
            EventBody::SegmentIncompleteQueued(queued) => {
                agree(is_incomplete(&queued.path), Conflict::RecordingPath)?;
            }
            EventBody::SegmentIncomplete(incomplete) => {
                let path = agree(is_incomplete(&incomplete.path), Conflict::RecordingPath);
                path.and(self.settle(RecordingResult::Incomplete))?;
            }
            _ => {}
        }
        Ok(())
    }

    fn verdict_is_possible(&self) -> Result<(), Conflict> {
        let impossible = self.cannot_be_valid && self.capture_valid == Some(true);
        agree(!impossible, Conflict::Verdict)
    }

    fn settle(&mut self, result: RecordingResult) -> Result<(), Conflict> {
        let may_change = matches!(self.result, None | Some(RecordingResult::Failed));
        agree(may_change || self.result == Some(result), Conflict::Result)?;
        self.result = Some(result);
        Ok(())
    }
}

/// Comes before the extension of an unfinished recording.
const INCOMPLETE: &str = ".incomplete";

/// The directory and the name in a path of the recorder. The text counts, not
/// where it leads, because two spellings can lead to one file.
fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// Divides before the last dot of the name.
fn split_extension(path: &str) -> (&str, &str) {
    let name = path.len() - split(path).1.len();
    let dot = path[name..].rfind('.').map_or(path.len(), |dot| name + dot);
    path.split_at(dot)
}
