//! The evidence for one accepted recording.

use super::session::{Conflict, agree};
use crate::{AcknowledgementPhase, EventBody, EventId, FrameLoss, PerCamera, SegmentRef, Validity};
use std::{mem, num::NonZeroU64, sync::Arc};

/// What the events prove about a recording.
///
/// The accepted `request` comes first and the result last. A recording is stored
/// as valid only if each of these facts comes exactly once in between, in any
/// order, because several threads report them:
///
/// | Event | What it has to say |
/// |---|---|
/// | `acknowledgement` command-issued | no failure |
/// | `capture-complete` | exactly the cameras and frames of the settings |
/// | `acknowledgement` completed | no failure, and when the output was low again |
/// | `frame-loss` segment-summary | valid, without any loss |
/// | `writer-start` | the accepted path |
///
/// A fact that says something else is doubt. So are an `integrity-fault` that
/// names the recording, a low-failed `acknowledgement`,
/// `segment-incomplete-queued` and a fault of its acquisition before
/// `capture-complete`, whatever recording it names. No event may call a doubtful
/// recording valid, neither before nor after the doubt. The results are:
///
/// | Event | What it needs |
/// |---|---|
/// | `writer-complete` | all five facts, the accepted path and the verdict of the summary |
/// | `segment-incomplete` | both facts of the acknowledgement, the path of the unfinished file, no `capture-complete` and no summary |
/// | `writer-failure` | both facts of the acknowledgement |
///
/// Everything else contradicts the other events. A file is only known to exist if
/// an event says so with the path that the recording has to have. All events
/// repeat the acquisition and the settings of the acceptance.
/// `capacity-released`, `publication-continuity` and `publication-drained` prove
/// nothing more.
pub(super) struct Recording {
    /// Counts from 0 in the order of the acceptance.
    pub number: usize,
    pub segment: SegmentRef,
    /// The frames that a whole capture has. Without known settings, it is disputed.
    expected: Option<Arc<PerCamera<u64>>>,
    /// By [`Fact`].
    known: [bool; 5],
    /// A fact speaks against it.
    is_doubtful: bool,
    /// An event about it contradicts the others.
    is_disputed: bool,
    /// Of the segment summary.
    verdict: Option<bool>,
    pub result: Option<RecordingResult>,
    /// Only a release after the result proves the slot was drained for tuning.
    pub released: bool,
}

#[derive(Clone, Copy)]
enum Fact {
    Signalled,
    Captured,
    Acknowledged,
    Judged,
    Writing,
}

/// How a recording ended, as far as its events prove it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordingResult {
    /// It is stored under its reserved path, and all evidence is there.
    Valid,
    /// It is stored as valid, but the events do not prove that.
    Unproven,
    /// It is stored, and an event speaks against it.
    Invalid,
    /// The capture was cut off. What there is of it has the path of an unfinished
    /// file.
    Incomplete,
    /// It could not be stored.
    Failed,
}

impl Recording {
    pub fn new(number: usize, segment: &SegmentRef, expected: Option<Arc<PerCamera<u64>>>) -> Self {
        Self {
            number,
            segment: segment.clone(),
            expected,
            known: [false; 5],
            is_doubtful: false,
            is_disputed: false,
            verdict: None,
            result: None,
            released: false,
        }
    }

    pub fn is_of(&self, acquisition: NonZeroU64) -> bool {
        self.segment.capture_acquisition_index == acquisition
    }

    /// Whether the cameras of this acquisition still work for it.
    pub fn is_captured_in(&self, acquisition: NonZeroU64) -> bool {
        self.is_of(acquisition) && !self.known[Fact::Captured as usize] && self.result.is_none()
    }

    pub fn doubt(&mut self) -> Result<(), Conflict> {
        self.is_doubtful = true;
        if let Some(RecordingResult::Valid | RecordingResult::Unproven) = self.result {
            self.result = Some(RecordingResult::Invalid);
        }
        agree(self.verdict != Some(true), Conflict::Verdict)
    }

    pub fn dispute(&mut self) {
        self.is_disputed = true;
        if self.result == Some(RecordingResult::Valid) {
            self.result = Some(RecordingResult::Unproven);
        }
    }

    pub fn observe(&mut self, body: &EventBody) -> Result<(), Conflict> {
        let judged = self.take(body);
        if judged.is_err() {
            self.dispute();
        }
        judged
    }

    fn take(&mut self, body: &EventBody) -> Result<(), Conflict> {
        match body {
            EventBody::Acknowledgement(event) => {
                let is_fine = event.failure.is_none() && !event.repeated_failure;
                match event.phase {
                    AcknowledgementPhase::CommandIssued => self.note(Fact::Signalled, is_fine),
                    AcknowledgementPhase::Completed => {
                        let is_over = event.low_completed_ns.is_some();
                        self.note(Fact::Acknowledged, is_fine && is_over)
                    }
                    AcknowledgementPhase::LowFailed => self.doubt(),
                    // A later version can add some.
                    AcknowledgementPhase::Other(_) => Ok(()),
                }
            }
            EventBody::IntegrityFault(_) => self.doubt(),
            EventBody::CaptureComplete(event) => {
                let expected = self.expected.as_deref();
                let is_whole = expected.is_none_or(|it| *it == event.frame_counts);
                self.note(Fact::Captured, is_whole)
            }
            EventBody::FrameLoss(FrameLoss::SegmentSummary(event)) => {
                let is_whole = event.losses.is_empty() && event.losses_omitted == 0;
                let is_sound = is_whole && !event.repeated_failure && !self.is_doubtful;
                self.verdict.get_or_insert(event.valid);
                self.note(Fact::Judged, event.valid && is_sound)
            }
            EventBody::WriterStart(event) => {
                self.note(Fact::Writing, true)?;
                self.has_path(&event.path)
            }
            EventBody::WriterComplete(event) => {
                let valid = event.validity == Validity::Valid;
                let is_agreed = agree(self.verdict == Some(valid), Conflict::Verdict);
                let is_whole = agree(self.known == [true; 5], Conflict::Place);
                let evidence = is_whole.and(is_agreed);
                let result = if !valid || self.is_doubtful {
                    RecordingResult::Invalid
                } else if self.is_disputed || evidence.is_err() {
                    RecordingResult::Unproven
                } else {
                    RecordingResult::Valid
                };
                self.settle(result, self.has_path(&event.path))?;
                evidence
            }
            EventBody::WriterFailure(_) => {
                self.settle(RecordingResult::Failed, Ok(()))?;
                self.is_answered()
            }
            EventBody::SegmentIncompleteQueued(event) => {
                let is_open = self.is_open();
                self.doubt()?;
                is_open?;
                self.has_incomplete_path(&event.path)
            }
            EventBody::SegmentIncomplete(event) => {
                let has_path = self.has_incomplete_path(&event.path);
                self.settle(RecordingResult::Incomplete, has_path)?;
                agree(self.verdict.is_none(), Conflict::Verdict)?;
                agree(!self.known[Fact::Captured as usize], Conflict::Place)?;
                self.is_answered()
            }
            _ => Ok(()),
        }
    }

    /// Nothing can come after the result.
    fn is_open(&self) -> Result<(), Conflict> {
        agree(self.result.is_none(), Conflict::Place)
    }

    /// The acknowledgement ends also if the capture is cut off.
    fn is_answered(&self) -> Result<(), Conflict> {
        let is_known = |fact| self.known[fact as usize];
        let is_over = is_known(Fact::Signalled) && is_known(Fact::Acknowledged);
        agree(is_over, Conflict::Place)
    }

    fn note(&mut self, fact: Fact, is_sound: bool) -> Result<(), Conflict> {
        let is_new = !mem::replace(&mut self.known[fact as usize], true);
        let is_due = self.is_open().and(agree(is_new, Conflict::Place));
        is_due.and(if is_sound { Ok(()) } else { self.doubt() })
    }

    /// The first result stays.
    fn settle(
        &mut self,
        result: RecordingResult,
        has_path: Result<(), Conflict>,
    ) -> Result<(), Conflict> {
        self.is_open()?;
        has_path?;
        self.result = Some(result);
        Ok(())
    }

    fn has_path(&self, path: &str) -> Result<(), Conflict> {
        let reserved = self.segment.event_id.as_str();
        agree(path == reserved, Conflict::RecordingPath)
    }

    fn has_incomplete_path(&self, path: &str) -> Result<(), Conflict> {
        let expected = incomplete_path(&self.segment.event_id);
        agree(path == expected, Conflict::RecordingPath)
    }
}

/// Comes before the extension of an unfinished recording.
const INCOMPLETE: &str = ".incomplete";

/// The name of the file that a request reserves. Nothing if a file of that name
/// cannot be a recording, or only an unfinished one.
pub fn recording_name(id: &EventId) -> Option<&str> {
    let (_, name) = split(id.as_str());
    let is_usual = matches!(split_extension(name), (stem, ".h5") if !stem.is_empty())
        && !name.contains(INCOMPLETE)
        && !name.contains('\0');
    is_usual.then_some(name)
}

/// Where the recorder stores what there is of a capture that was cut off.
pub fn incomplete_path(id: &EventId) -> String {
    let (stem, extension) = split_extension(id.as_str());
    format!("{stem}{INCOMPLETE}{extension}")
}

/// The directory and the name in a path of the recorder. The text counts, not
/// where it leads, because two spellings can lead to one file.
pub(super) fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// Divides before the last dot of the name.
fn split_extension(path: &str) -> (&str, &str) {
    let name = path.len() - split(path).1.len();
    let dot = path[name..].rfind('.').map_or(path.len(), |dot| name + dot);
    path.split_at(dot)
}
