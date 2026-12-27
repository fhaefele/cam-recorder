//! The evidence for one accepted recording.

use super::session::{Conflict, agree};
use crate::{AcknowledgementPhase, EventBody, EventId, FrameLoss, PerCamera, SegmentRef, Validity};
use std::sync::Arc;

/// What the events prove about a recording.
///
/// It is valid only by a complete chain. Every link comes once and in this
/// order, and says what the last column asks for:
///
/// | Step after it | Event | What it has to say |
/// |---|---|---|
/// | `Accepted` | `request` | see [`Run`](super::run::Run) |
/// | `Signalled` | `acknowledgement` command-issued | no failure |
/// | `Captured` | `capture-complete` | exactly the cameras and frames of the settings, while its acquisition runs |
/// | `Acknowledged` | `acknowledgement` completed | no failure, and when the output was low again |
/// | `Judged` | `frame-loss` segment-summary | valid, without any loss, while its acquisition runs |
/// | `Writing` | `writer-start` | the accepted path |
/// | `Settled` | `writer-complete` | the accepted path and the same verdict |
/// | `Settled` | `capacity-released`, `publication-continuity`, `publication-drained` | nothing more |
///
/// An `integrity-fault` before `Writing`, a low-failed `acknowledgement` before
/// `Judged` and every link that says something else are doubt. A doubtful
/// recording goes on, but only as an invalid or an incomplete one:
///
/// | Step before | Event | What it has to say |
/// |---|---|---|
/// | `Signalled` | `acknowledgement` completed | nothing, the capture was cut off |
/// | `Acknowledged` | `writer-start` | the accepted path |
/// | `Writing` | `segment-incomplete-queued` | the path of the unfinished file, and no verdict before |
/// | `Acknowledged`, `Writing`, a failure | `segment-incomplete` | the same |
/// | `Acknowledged`, `Writing` | `writer-failure` | nothing |
///
/// Everything else contradicts the events before it, which is doubt too. A file
/// is only known to exist if an event says so with the path that the recording
/// has to have. All events repeat the acquisition and the settings of the
/// acceptance.
pub(super) struct Recording {
    /// Counts from 0 in the order of the acceptance.
    pub number: usize,
    pub segment: SegmentRef,
    /// The frames that a whole capture has, if the settings are known.
    expected: Option<Arc<PerCamera<u64>>>,
    step: Step,
    is_doubtful: bool,
    /// Of the segment summary.
    verdict: Option<bool>,
    pub result: Option<RecordingResult>,
}

#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Step {
    Accepted,
    Signalled,
    Captured,
    Acknowledged,
    Judged,
    Writing,
    Settled,
}

/// How a recording ended, as far as the events prove it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordingResult {
    /// Stored under its reserved name, with all evidence that it is valid.
    Valid,
    /// It is stored, and nothing proves that it is valid.
    Invalid,
    /// The capture ended early and was stored as incomplete.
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
            step: Step::Accepted,
            is_doubtful: false,
            verdict: None,
            result: None,
        }
    }

    /// Whether the cameras still work for it.
    pub fn is_captured(&self) -> bool {
        self.step >= Step::Judged
    }

    pub fn doubt(&mut self) {
        self.is_doubtful = true;
        if self.result == Some(RecordingResult::Valid) {
            self.result = Some(RecordingResult::Invalid);
        }
    }

    /// `is_running` tells whether the cameras can still deliver its frames.
    pub fn observe(&mut self, body: &EventBody, is_running: bool) -> Result<(), Conflict> {
        let judged = self.advance(body, is_running);
        if judged.is_err() {
            self.doubt();
        }
        judged
    }

    fn advance(&mut self, body: &EventBody, is_running: bool) -> Result<(), Conflict> {
        let step = self.step;
        // The chain of a capture that was cut off or not whole.
        let is_lost = self.is_doubtful && self.verdict.is_none();
        let can_be_written = step == Step::Judged || step == Step::Acknowledged && is_lost;
        match body {
            EventBody::Acknowledgement(event) => {
                let is_fine = event.failure.is_none() && !event.repeated_failure;
                match event.phase {
                    AcknowledgementPhase::CommandIssued => {
                        self.doubt_unless(is_fine);
                        self.go_to(Step::Signalled, step == Step::Accepted)
                    }
                    AcknowledgementPhase::Completed => {
                        self.doubt_unless(is_fine && event.low_completed_ns.is_some());
                        let is_due = step == Step::Captured || step == Step::Signalled && is_lost;
                        self.go_to(Step::Acknowledged, is_due)
                    }
                    AcknowledgementPhase::LowFailed => {
                        self.doubt();
                        agree(self.verdict != Some(true), Conflict::Verdict)
                    }
                    AcknowledgementPhase::Other(_) => Err(Conflict::Place),
                }
            }
            EventBody::IntegrityFault(_) => {
                self.doubt();
                agree(self.verdict != Some(true), Conflict::Verdict)?;
                agree(step < Step::Writing, Conflict::Place)
            }
            EventBody::CaptureComplete(event) => {
                self.doubt_unless(self.expected.as_deref() == Some(&event.frame_counts));
                self.go_to(Step::Captured, is_running && step == Step::Signalled)
            }
            EventBody::FrameLoss(FrameLoss::SegmentSummary(event)) => {
                let is_whole = event.losses.is_empty() && event.losses_omitted == 0;
                self.doubt_unless(event.valid && is_whole && !event.repeated_failure);
                self.verdict.get_or_insert(event.valid);
                self.go_to(Step::Judged, is_running && step == Step::Acknowledged)?;
                agree(event.valid != self.is_doubtful, Conflict::Verdict)
            }
            EventBody::WriterStart(event) => {
                self.go_to(Step::Writing, can_be_written)?;
                self.has_path(&event.path)
            }
            EventBody::WriterComplete(event) => {
                let valid = event.validity == Validity::Valid;
                let has_path = self.has_path(&event.path);
                let is_agreed = self.verdict == Some(valid);
                self.doubt_unless(valid);
                if has_path.is_ok() {
                    self.settle(if self.is_doubtful {
                        RecordingResult::Invalid
                    } else {
                        RecordingResult::Valid
                    });
                }
                self.go_to(Step::Settled, step == Step::Writing)?;
                has_path?;
                agree(is_agreed, Conflict::Verdict)
            }
            EventBody::WriterFailure(_) => {
                self.settle(RecordingResult::Failed);
                self.go_to(Step::Settled, step == Step::Writing || can_be_written)
            }
            EventBody::SegmentIncompleteQueued(event) => {
                self.go_to(Step::Writing, step == Step::Writing && is_lost)?;
                self.has_incomplete_path(&event.path)
            }
            EventBody::SegmentIncomplete(event) => {
                let has_failed = self.result == Some(RecordingResult::Failed);
                let is_due = step == Step::Writing || can_be_written || has_failed;
                let has_path = self.has_incomplete_path(&event.path);
                if has_path.is_ok() {
                    self.settle(RecordingResult::Incomplete);
                }
                self.go_to(Step::Settled, is_due && is_lost)?;
                has_path
            }
            EventBody::CapacityReleased(_)
            | EventBody::PublicationContinuity(_)
            | EventBody::PublicationDrained(_) => agree(step == Step::Settled, Conflict::Place),
            _ => Err(Conflict::Place),
        }
    }

    fn doubt_unless(&mut self, proof: bool) {
        if !proof {
            self.doubt();
        }
    }

    /// The step is taken in any case, so that the events after it are judged by
    /// themselves.
    fn go_to(&mut self, next: Step, is_due: bool) -> Result<(), Conflict> {
        if self.step < next {
            self.step = next;
        }
        agree(is_due, Conflict::Place)
    }

    /// Only a failure can still turn into something else.
    fn settle(&mut self, result: RecordingResult) {
        if matches!(self.result, None | Some(RecordingResult::Failed)) {
            self.result = Some(result);
        }
    }

    fn has_path(&self, path: &str) -> Result<(), Conflict> {
        let reserved = self.segment.event_id.as_str();
        agree(path == reserved, Conflict::RecordingPath)
    }

    fn has_incomplete_path(&self, path: &str) -> Result<(), Conflict> {
        agree(
            path == incomplete_path(&self.segment.event_id),
            Conflict::RecordingPath,
        )
    }
}

/// Comes before the extension of an unfinished recording.
const INCOMPLETE: &str = ".incomplete";

/// The name of the file that a request reserved. Nothing if a file of that name
/// cannot be a recording, or only an unfinished one.
pub fn recording_name(id: &EventId) -> Option<&str> {
    let (_, name) = split(id.as_str());
    let is_usual = matches!(split_extension(name), (stem, ".h5") if !stem.is_empty())
        && !name.contains(INCOMPLETE)
        && !name.contains('\0');
    is_usual.then_some(name)
}

/// Where the recording is stored if its capture ended early.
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
