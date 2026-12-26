use crate::{
    Acknowledgement, Boundary, CameraAccounting, CameraFrames, Frame, Group, Loss, OutputSwitch,
    Rejections, Segment, TriggerEvidence, TriggerRequest, accounting::frame_losses, claim::Claim,
};
use cam_recorder_events::{HostNanos, SegmentRef};
use cam_recorder_model::SegmentWindow;
use std::{collections::VecDeque, ops::Range, sync::Arc};

/// An accepted segment that still belongs to the selector.
pub(crate) struct Capture<H> {
    pub recording_number: u64,
    identity: SegmentRef,
    window: SegmentWindow,
    trigger: Commit,
    pub acknowledgement: Progress,
    /// The groups that were observed for this segment.
    groups: Range<u64>,
    /// The end of the groups whose frames were not cut.
    whole_end: u64,
    /// By camera, then by position.
    frames: Vec<Vec<Frame<H>>>,
    /// Why the window is not full.
    ended: Option<String>,
}

/// The evidence of a trigger without its acknowledgement.
pub(crate) struct Commit {
    pub request: TriggerRequest,
    pub decided_ns: HostNanos,
    pub committed_ns: HostNanos,
    pub boundary: Boundary,
}

/// How far the pulse on the acknowledgement output has come.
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
        window: SegmentWindow,
        trigger: Commit,
        history: VecDeque<Vec<Frame<H>>>,
    ) -> Self {
        let end = trigger.boundary.group + 1;
        let cameras = trigger.boundary.frame_ids.len();
        let total = window.total_frames() as usize;
        let mut capture = Self {
            recording_number,
            identity,
            window,
            trigger,
            acknowledgement: Progress::Committed,
            groups: end - history.len() as u64..end,
            whole_end: end,
            frames: (0..cameras).map(|_| Vec::with_capacity(total)).collect(),
            ended: None,
        };
        for frames in history {
            capture.append(frames.into_iter().map(Some));
        }
        capture
    }

    fn append(&mut self, frames: impl IntoIterator<Item = Option<Frame<H>>>) {
        for (camera, frame) in self.frames.iter_mut().zip(frames) {
            camera.extend(frame);
        }
    }

    /// A group without a camera has to be [`cut`](Self::cut) afterwards.
    pub fn push(&mut self, group: Group<H>) {
        self.groups.end = group.index + 1;
        self.whole_end = self.groups.end;
        self.append(group.frames);
    }

    pub fn is_full(&self) -> bool {
        let total = self.window.total_frames() as usize;
        self.frames.iter().all(|frames| frames.len() == total)
    }

    /// The groups whose pairing has to be proven.
    pub const fn whole_groups(&self) -> Range<u64> {
        self.groups.start..self.whole_end
    }

    /// Takes away the frames of `first_group` and all later ones, except for
    /// those that are known to belong to their group, up to the first other one
    /// of the same camera.
    pub fn cut(&mut self, first_group: u64, on_time: &[Vec<bool>], cause: &str) {
        let is_usable = |group: u64, camera: usize| {
            let Some(offset) = group.checked_sub(first_group) else {
                return true;
            };
            let cameras = usize::try_from(offset).ok().and_then(|n| on_time.get(n));
            cameras.is_some_and(|cameras| cameras[camera])
        };
        for (camera, frames) in self.frames.iter_mut().enumerate() {
            let usable = (self.groups.start..)
                .take(frames.len())
                .take_while(|&group| is_usable(group, camera));
            let usable = usable.count();
            frames.truncate(usable);
        }
        self.whole_end = self.whole_end.min(first_group.max(self.groups.start));
        self.end(cause);
    }

    pub fn end(&mut self, cause: &str) {
        if !self.is_full() {
            self.ended.get_or_insert_with(|| cause.into());
        }
    }

    /// Separates the images from what is needed to judge them.
    pub fn split(
        self,
        acknowledgement: Acknowledgement,
        camera_ids: &[String],
        rejections: Rejections,
    ) -> (Segment<H>, Claim) {
        let boundary_ids = &self.trigger.boundary.frame_ids;
        let boundary_is_outside = self.window.pre_trigger_frames() == 0;
        let mut losses = Vec::new();
        for ((camera_id, frames), &id) in camera_ids.iter().zip(&self.frames).zip(boundary_ids) {
            let boundary = boundary_is_outside.then_some(id);
            losses.extend(frame_losses(camera_id, frames, boundary));
        }
        let failure = acknowledgement.failure();
        losses.extend(failure.map(|failure| Loss::Acknowledgement { failure }));
        let claim = Claim {
            whole_groups: self.whole_groups(),
            kept: self
                .frames
                .iter()
                .map(|frames| self.groups.start..self.groups.start + frames.len() as u64)
                .collect(),
            end_group: self.groups.end,
            losses,
            ended: self.ended,
        };
        let cameras = camera_ids.iter().zip(self.frames);
        let segment = Segment {
            recording_number: self.recording_number,
            identity: self.identity,
            window: self.window,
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
                    accounting: CameraAccounting::of(self.window, &frames),
                    frames,
                })
                .collect(),
            rejections,
            in_use: Arc::new(()),
        };
        (segment, claim)
    }
}
