use super::{
    reader::{Decoded, Entry},
    trouble::{Trouble, Troubles},
};
use crate::{
    AcknowledgementPhase, ConfigurationApplied, Decision, Event, EventBody, EventId, FrameLoss,
    HostNanos, PerCamera, PreviewReady, RecordingSummary, SegmentRef, SessionStart, Startup,
    Validity,
};
use std::{
    collections::{HashMap, hash_map::Entry as Slot},
    fmt, mem,
    num::NonZeroU64,
    path::Path,
};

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
    ///   reserved path has. A capture is not valid if it has losses, if a
    ///   camera has no frames or another number of them than the others, if a
    ///   fault names it or if its acknowledgement failed.
    /// - A finished recording has the path that was reserved for it and is
    ///   valid exactly if its capture was. No event changes that verdict, the
    ///   frame counts, or the result of a recording that has a file.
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
    /// event, so nothing proves that a session had no error.
    ///
    /// The session can say itself that something went wrong, see
    /// [`LogReader::reported_trouble`](super::LogReader::reported_trouble).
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
    FrameCounts,
    Verdict,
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
            Self::FrameCounts => "has other frame counts than the capture that was complete before",
            Self::Verdict => "contradicts what is known about the validity of the recording",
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

/// What a line says that every event has, and its own facts unless this version
/// does not know the event.
#[derive(Clone, Copy)]
pub(crate) struct Facts<'a> {
    monotonic_ns: HostNanos,
    acquisition_index: NonZeroU64,
    configuration_revision: u64,
    body: Option<&'a EventBody>,
}

impl<'a> Facts<'a> {
    /// Nothing if the line is damaged.
    fn of(entry: &'a Entry) -> Option<Self> {
        let record = entry.content.as_ref().ok()?;
        let body = match &record.body {
            Decoded::Event(body) => Some(body),
            Decoded::Unknown => None,
            Decoded::Invalid(_) => return None,
        };
        Some(Self {
            monotonic_ns: record.monotonic_ns,
            acquisition_index: record.acquisition_index,
            configuration_revision: record.configuration_revision,
            body,
        })
    }
}

impl<'a> From<&'a Event> for Facts<'a> {
    fn from(event: &'a Event) -> Self {
        Self {
            monotonic_ns: event.monotonic_ns,
            acquisition_index: event.acquisition_index,
            configuration_revision: event.written_revision(),
            body: Some(&event.body),
        }
    }
}

/// Judges from the events of a session how it ended, for the reader of a log and
/// for the command that shows the session.
///
/// The recorder writes many facts more than once. The end of a session is known
/// only if all of them agree, so that no single line has to be trusted.
#[derive(Default)]
pub(crate) struct Session {
    run: Option<Box<Run>>,
    /// From `shutdown-complete`, if it agrees with the lines before it.
    summary: Option<RecordingSummary>,
    /// The first reason why the end is unknown.
    problem: Option<UnknownEnd>,
    troubles: Troubles,
}

impl Session {
    pub(super) fn observe_entry(&mut self, entry: &Entry) {
        self.observe(entry.line, Facts::of(entry));
    }

    /// Takes the next event, or nothing for a damaged line. The recordings are
    /// also followed after a problem, as far as possible.
    pub(crate) fn observe(&mut self, line: u64, facts: Option<Facts>) {
        if let Some(body) = facts.and_then(|facts| facts.body) {
            self.troubles.observe(body);
        }
        let is_over = self.summary.is_some();
        let taken = match facts {
            Some(facts) => self.take(line, facts),
            None => Err(UnknownEnd::Unreadable { line }),
        };
        let judged = if is_over {
            Err(UnknownEnd::LinesAfterShutdown)
        } else {
            taken
        };
        if let Err(problem) = judged {
            self.problem.get_or_insert(problem);
        }
    }

    fn take(&mut self, line: u64, facts: Facts) -> Result<(), UnknownEnd> {
        let contradiction = |conflict| UnknownEnd::Contradiction { line, conflict };
        match (&mut self.run, facts.body) {
            (None, Some(EventBody::SessionStart(start))) => {
                let run = self.run.insert(Box::new(Run::new(facts, start)));
                run.follow(facts).map_err(contradiction)
            }
            (None, _) => {
                // Its recordings count all the same.
                let run = self.run.insert(Box::new(Run::without_start(facts)));
                let _ = run.observe(facts);
                Err(UnknownEnd::NoStart)
            }
            (Some(_), Some(EventBody::SessionStart(_))) => Err(UnknownEnd::SeveralStarts),
            (Some(run), _) => {
                let summary = run.observe(facts).map_err(contradiction)?;
                self.summary = self.summary.or(summary);
                Ok(())
            }
        }
    }

    /// The judgement if no line follows.
    pub(crate) fn end(&self) -> SessionEnd {
        match (self.problem, self.summary) {
            (Some(reason), _) => SessionEnd::Unknown(reason),
            (None, Some(summary)) => SessionEnd::Stopped(summary),
            (None, None) => SessionEnd::Unknown(UnknownEnd::NoShutdown),
        }
    }

    /// See [`LogReader::reported_trouble`](super::LogReader::reported_trouble).
    pub(crate) fn reported_trouble(&self) -> Option<&Trouble> {
        self.troubles.first()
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

/// What the lines so far say about a running session. It is not larger than
/// the lines themselves.
struct Run {
    started_ns: HostNanos,
    configuration_path: String,
    run_directory: String,
    /// From the first `startup`.
    run_id: Option<String>,
    acquisition: NonZeroU64,
    /// There was a `startup` in this acquisition.
    acquisition_started: bool,
    /// From the last `startup`, if there was one.
    cameras: Option<u64>,
    newest_revision: u64,
    rejected: u64,
    /// The directory of the recordings, exactly as the first one spells it.
    recordings_directory: Option<String>,
    accepted: HashMap<EventId, Recording>,
}

struct Recording {
    /// Counts from 0 in the order of the acceptance.
    number: usize,
    segment: SegmentRef,
    /// Some event spoke against it. Then it is never called valid.
    is_doubtful: bool,
    /// Of the complete capture, whether they are right or not.
    frame_counts: Option<PerCamera<u64>>,
    /// Whether the capture was valid, as soon as that was decided.
    capture_valid: Option<bool>,
    /// The recorder can try again after a failure, so the last one counts.
    result: Option<RecordingResult>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum RecordingResult {
    Valid,
    Invalid,
    Incomplete,
    Failed,
}

fn agree(same: bool, conflict: Conflict) -> Result<(), Conflict> {
    if same { Ok(()) } else { Err(conflict) }
}

impl Run {
    fn new(facts: Facts, start: &SessionStart) -> Self {
        Self {
            configuration_path: start.configuration_path.clone(),
            run_directory: start.run_directory.clone(),
            ..Self::without_start(facts)
        }
    }

    /// For events whose `session-start` is missing.
    fn without_start(facts: Facts) -> Self {
        Self {
            started_ns: facts.monotonic_ns,
            configuration_path: String::new(),
            run_directory: String::new(),
            run_id: None,
            acquisition: NonZeroU64::MIN,
            acquisition_started: false,
            cameras: None,
            newest_revision: 0,
            rejected: 0,
            recordings_directory: None,
            accepted: HashMap::new(),
        }
    }

    /// Takes the facts of an intact line, or tells what they contradict.
    /// Returns the confirmed summary of the last event.
    ///
    /// Every fact is noted before it is compared. The recordings are then still
    /// known after a contradiction.
    fn observe(&mut self, facts: Facts) -> Result<Option<RecordingSummary>, Conflict> {
        let followed = self.follow(facts);
        let summary = facts.body.map_or(Ok(None), |body| self.take(facts, body));
        followed.and(summary)
    }

    fn take(
        &mut self,
        facts: Facts,
        body: &EventBody,
    ) -> Result<Option<RecordingSummary>, Conflict> {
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
                self.acquisition = restart.next_acquisition_index;
                self.acquisition_started = false;
                agree(next == Some(self.acquisition), Conflict::Acquisition)?;
            }
            EventBody::Request(request) => {
                let taken = match &request.decision {
                    Decision::Accepted { segment, .. } => self.accept(segment),
                    Decision::Rejected { .. } => {
                        self.rejected += 1;
                        Ok(())
                    }
                };
                agree(self.acquisition_started, Conflict::RequestBeforeStartup)?;
                taken?;
            }
            EventBody::ShutdownComplete(shutdown) => {
                agree(
                    facts.configuration_revision == self.newest_revision,
                    Conflict::Revision,
                )?;
                self.confirm(&shutdown.summary)?;
                return Ok(Some(shutdown.summary));
            }
            _ => {
                if let Some(segment) = body.segment() {
                    let cameras = self.cameras;
                    let (recording, known) = self.recording(segment);
                    known.and(recording.observe(body, cameras))?;
                }
            }
        }
        Ok(None)
    }

    /// The facts that every event has, also one of a later version.
    fn follow(&mut self, facts: Facts) -> Result<(), Conflict> {
        self.newest_revision = self.newest_revision.max(facts.configuration_revision);
        agree(
            facts.monotonic_ns >= self.started_ns,
            Conflict::OlderThanStart,
        )?;
        agree(
            facts.acquisition_index == self.acquisition,
            Conflict::Acquisition,
        )
    }

    fn start_acquisition(&mut self, startup: &Startup) -> Result<(), Conflict> {
        let is_running = mem::replace(&mut self.acquisition_started, true);
        self.cameras = Some(startup.camera_count);
        self.has_directory(&startup.run_directory)?;
        self.contains(&startup.effective_configuration_path)?;
        agree(
            startup.configuration_path == self.configuration_path,
            Conflict::ConfigurationPath,
        )?;
        let run_id = self.run_id.get_or_insert_with(|| startup.run_id.clone());
        agree(*run_id == startup.run_id, Conflict::RunId)?;
        agree(!is_running, Conflict::RepeatedStartup)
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
        let possible = self.can_accept(segment);
        let number = self.accepted.len();
        match self.accepted.entry(segment.event_id.clone()) {
            Slot::Occupied(slot) => {
                // Not more than one of the two can be in the file.
                slot.into_mut().doubt();
                possible.and(Err(Conflict::RepeatedAcceptance))
            }
            Slot::Vacant(slot) => {
                slot.insert(Recording::new(number, segment));
                possible
            }
        }
    }

    fn can_accept(&mut self, segment: &SegmentRef) -> Result<(), Conflict> {
        self.contains(segment.event_id.as_str())?;
        // The same directory in the same words and a name of its own mean a file
        // of its own. An incomplete recording has a name that no other can have.
        let (directory, name) = split(segment.event_id.as_str());
        let first = self
            .recordings_directory
            .get_or_insert_with(|| directory.to_owned());
        agree(first == directory, Conflict::RunDirectory)?;
        let is_usual = matches!(split_extension(name), (stem, ".h5") if !stem.is_empty())
            && !name.contains(INCOMPLETE)
            && !name.contains('\0');
        agree(is_usual, Conflict::RecordingPath)?;
        agree(
            segment.capture_acquisition_index == self.acquisition,
            Conflict::Acquisition,
        )
    }

    /// The recording that another event is about, and whether it was accepted
    /// like that. An event about any other proves that its request is missing.
    ///
    /// If the event has another acquisition or other settings, something else
    /// claims the same file.
    fn recording(&mut self, segment: &SegmentRef) -> (&mut Recording, Result<(), Conflict>) {
        let number = self.accepted.len();
        match self.accepted.entry(segment.event_id.clone()) {
            Slot::Occupied(slot) => {
                let recording = slot.into_mut();
                if recording.segment == *segment {
                    (recording, Ok(()))
                } else {
                    recording.doubt();
                    (recording, Err(Conflict::Acceptance))
                }
            }
            Slot::Vacant(slot) => (
                slot.insert(Recording::new(number, segment)),
                Err(Conflict::NeverAccepted),
            ),
        }
    }

    fn confirm(&self, summary: &RecordingSummary) -> Result<(), Conflict> {
        let events = self.counts();
        for (what, summary, events) in [
            ("valid recording", summary.saved_valid, events.saved_valid),
            (
                "invalid recording",
                summary.saved_invalid,
                events.saved_invalid,
            ),
            (
                "incomplete recording",
                summary.incomplete,
                events.incomplete,
            ),
            (
                "publication failure",
                summary.publication_failures,
                events.publication_failures,
            ),
            ("rejected request", summary.rejected, events.rejected),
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

    fn counts(&self) -> RecordingSummary {
        let mut counts = RecordingSummary {
            rejected: self.rejected,
            ..RecordingSummary::default()
        };
        for recording in self.accepted.values() {
            *match recording.result {
                Some(RecordingResult::Valid) => &mut counts.saved_valid,
                Some(RecordingResult::Invalid) => &mut counts.saved_invalid,
                Some(RecordingResult::Incomplete) => &mut counts.incomplete,
                Some(RecordingResult::Failed) | None => &mut counts.publication_failures,
            } += 1;
        }
        counts
    }
}

impl Recording {
    fn new(number: usize, segment: &SegmentRef) -> Self {
        Self {
            number,
            segment: segment.clone(),
            is_doubtful: false,
            frame_counts: None,
            capture_valid: None,
            result: None,
        }
    }

    /// `cameras` is their number, if it is known.
    fn observe(&mut self, body: &EventBody, cameras: Option<u64>) -> Result<(), Conflict> {
        let reserved = self.segment.event_id.as_str();
        let is_incomplete = |path: &str| {
            let (stem, extension) = split_extension(reserved);
            path == format!("{stem}{INCOMPLETE}{extension}")
        };
        match body {
            EventBody::Acknowledgement(acknowledgement) => {
                let failed = acknowledgement.failure.is_some()
                    || acknowledgement.repeated_failure
                    || acknowledgement.phase == AcknowledgementPhase::LowFailed;
                self.refute_if(failed)?;
            }
            EventBody::IntegrityFault(_) => self.refute_if(true)?,
            EventBody::CaptureComplete(capture) => {
                let counts = &capture.frame_counts;
                if self.frame_counts.get_or_insert_with(|| counts.clone()) != counts {
                    self.doubt();
                    return Err(Conflict::FrameCounts);
                }
                let first = counts.values().next().copied().unwrap_or(0);
                let is_whole = first > 0
                    && counts.values().all(|&count| count == first)
                    && cameras.is_none_or(|cameras| cameras == counts.len() as u64);
                self.refute_if(!is_whole)?;
            }
            EventBody::FrameLoss(FrameLoss::SegmentSummary(summary)) => {
                let without_loss = summary.losses.is_empty() && summary.losses_omitted == 0;
                let verdict = *self.capture_valid.get_or_insert(summary.valid);
                let is_refuted = !summary.valid || !without_loss || summary.repeated_failure;
                self.refute_if(is_refuted || self.is_doubtful)?;
                agree(verdict == summary.valid, Conflict::Verdict)?;
            }
            EventBody::WriterStart(start) => {
                let has_path = start.path == reserved;
                if !has_path {
                    self.doubt();
                }
                self.is_open()?;
                agree(has_path, Conflict::RecordingPath)?;
            }
            EventBody::WriterComplete(complete) => {
                let has_path = complete.path == reserved;
                let valid = complete.validity == Validity::Valid;
                // With another path, nothing proves that this one was stored.
                if !valid || !has_path {
                    self.doubt();
                }
                let settled = self.settle(if self.is_doubtful {
                    RecordingResult::Invalid
                } else {
                    RecordingResult::Valid
                });
                agree(has_path, Conflict::RecordingPath)?;
                let is_judged = self.frame_counts.is_some() && self.capture_valid == Some(valid);
                agree(is_judged, Conflict::Verdict)?;
                settled?;
            }
            EventBody::WriterFailure(_) => self.settle(RecordingResult::Failed)?,
            EventBody::SegmentIncompleteQueued(queued) => {
                let has_path = is_incomplete(&queued.path);
                self.doubt();
                self.is_open()?;
                agree(has_path, Conflict::RecordingPath)?;
            }
            EventBody::SegmentIncomplete(incomplete) => {
                let has_path = is_incomplete(&incomplete.path);
                let settled = self.settle(RecordingResult::Incomplete);
                agree(has_path, Conflict::RecordingPath)?;
                settled?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Notes evidence against the recording. A missing event is none.
    fn doubt(&mut self) {
        self.is_doubtful = true;
        if self.result == Some(RecordingResult::Valid) {
            self.result = Some(RecordingResult::Invalid);
        }
    }

    /// Notes evidence against the capture, which contradicts a verdict that it
    /// was valid.
    fn refute_if(&mut self, evidence: bool) -> Result<(), Conflict> {
        if !evidence {
            return Ok(());
        }
        self.doubt();
        agree(self.capture_valid != Some(true), Conflict::Verdict)
    }

    fn settle(&mut self, result: RecordingResult) -> Result<(), Conflict> {
        if self.result != Some(result) {
            self.is_open()?;
            self.result = Some(result);
        }
        Ok(())
    }

    /// Whether its file can still be written. After a failure it can, but an
    /// event that wants to write a stored one speaks against it.
    fn is_open(&mut self) -> Result<(), Conflict> {
        if matches!(self.result, None | Some(RecordingResult::Failed)) {
            return Ok(());
        }
        self.doubt();
        Err(Conflict::Result)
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
