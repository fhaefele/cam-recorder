use crate::{
    Acknowledgement, Boundary, CameraAccounting, CameraFrames, Extent, Frame, Group, Loss,
    OutputSwitch, Rejections, Segment, SegmentOutcome, TriggerEvidence, TriggerRequest, Windows,
    accounting::{frame_losses, is_listed},
    fault::ReportedFault,
};
use cam_recorder_events::{HostNanos, SegmentRef};

/// An accepted segment that still belongs to the selector.
#[derive(Debug)]
pub(crate) struct Capture<H> {
    pub recording_number: u64,
    pub identity: SegmentRef,
    pub windows: Windows,
    pub trigger: Commit,
    pub acknowledgement: Progress,
    /// The group at position 0.
    first_group: u64,
    /// The group after the last one that was observed for this segment.
    end_group: u64,
    /// The group after the last one whose pairing has to be proven.
    unproven_end: u64,
    /// By camera, then by position.
    frames: Vec<Vec<Frame<H>>>,
    /// Why the window is not full.
    ended: Option<String>,
}

/// The evidence of a trigger without its acknowledgement.
#[derive(Debug)]
pub(crate) struct Commit {
    pub request: TriggerRequest,
    pub decided_ns: HostNanos,
    pub committed_ns: HostNanos,
    pub boundary: Boundary,
}

/// How far the pulse on the acknowledgement output has come.
#[derive(Debug)]
pub(crate) enum Progress {
    Committed,
    High(OutputSwitch),
    Finished(Acknowledgement),
}

impl<H> Capture<H> {
    /// `history` holds the groups up to and including the boundary.
    pub fn new(
        recording_number: u64,
        identity: SegmentRef,
        windows: Windows,
        trigger: Commit,
        history: impl ExactSizeIterator<Item = Vec<Frame<H>>>,
    ) -> Self {
        let cameras = trigger.boundary.frame_ids.len();
        let end_group = trigger.boundary.group + 1;
        let mut capture = Self {
            recording_number,
            identity,
            windows,
            trigger,
            acknowledgement: Progress::Committed,
            first_group: end_group - history.len() as u64,
            end_group,
            unproven_end: end_group,
            frames: (0..cameras)
                .map(|_| Vec::with_capacity(windows.total()))
                .collect(),
            ended: None,
        };
        history.for_each(|frames| capture.append(frames));
        capture
    }

    fn append(&mut self, frames: Vec<Frame<H>>) {
        for (camera, frame) in self.frames.iter_mut().zip(frames) {
            camera.push(frame);
        }
    }

    pub fn push(&mut self, group: Group<H>) {
        self.end_group = group.index + 1;
        self.unproven_end = self.end_group;
        self.append(group.frames);
    }

    pub fn is_full(&self) -> bool {
        let total = self.windows.total();
        self.frames.iter().all(|frames| frames.len() == total)
    }

    pub const fn unproven_end(&self) -> u64 {
        self.unproven_end
    }

    /// Takes away the frames that a fault makes unusable. A window that is not
    /// full afterwards has ended with this cause.
    pub fn cut(&mut self, extent: &Extent, cause: &str) {
        if let Some(first_bad) = extent.first_group() {
            for (camera, frames) in self.frames.iter_mut().enumerate() {
                let usable = (self.first_group..)
                    .take(frames.len())
                    .take_while(|&group| extent.is_usable(group, camera))
                    .count();
                frames.truncate(usable);
            }
            self.unproven_end = self.unproven_end.min(first_bad);
        }
        self.end(cause);
    }

    pub fn end(&mut self, cause: &str) {
        if !self.is_full() {
            self.ended.get_or_insert_with(|| cause.into());
        }
    }

    /// Fixes the evidence. `objection` speaks against the pairing.
    pub fn freeze(
        self,
        acknowledgement: Acknowledgement,
        camera_ids: &[String],
        faults: &[ReportedFault],
        objection: Option<String>,
        rejections: Rejections,
    ) -> Segment<H> {
        let boundary_ids = &self.trigger.boundary.frame_ids;
        let boundary_is_outside = self.windows.pre_trigger_frames == 0;
        let mut losses = Vec::new();
        for ((camera_id, frames), &id) in camera_ids.iter().zip(&self.frames).zip(boundary_ids) {
            let boundary = boundary_is_outside.then_some(id);
            losses.extend(frame_losses(camera_id, frames, boundary));
        }
        let failure = acknowledgement.failure();
        losses.extend(failure.map(|failure| Loss::Acknowledgement { failure }));
        let concerns = |fault: &&ReportedFault| {
            let first = fault.first_group;
            first.is_none_or(|first| first < self.end_group) && !is_listed(&fault.fault, &losses)
        };
        let faults: Vec<_> = faults.iter().filter(concerns).collect();
        losses.extend(faults.iter().map(|f| Loss::Integrity(f.fault.clone())));
        losses.extend(objection.map(Loss::Correspondence));
        let outcome = match self.ended {
            None => SegmentOutcome::of_full_window(losses),
            Some(cause) => {
                losses.push(Loss::CaptureEnded {
                    cause: cause.clone(),
                });
                SegmentOutcome::Incomplete { cause, losses }
            }
        };
        let cameras = camera_ids.iter().zip(self.frames);
        Segment {
            recording_number: self.recording_number,
            identity: self.identity,
            windows: self.windows,
            trigger: TriggerEvidence {
                request: self.trigger.request,
                decided_ns: self.trigger.decided_ns,
                committed_ns: self.trigger.committed_ns,
                boundary: self.trigger.boundary,
                acknowledgement,
            },
            cameras: cameras
                .map(|(camera_id, frames)| CameraFrames {
                    camera_id: camera_id.clone(),
                    accounting: CameraAccounting::of(self.windows, &frames),
                    frames,
                })
                .collect(),
            outcome,
            rejections,
        }
    }
}
