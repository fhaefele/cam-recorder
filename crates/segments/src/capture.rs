use crate::{
    Acknowledgement, Boundary, CameraAccounting, CameraFrames, Group, Loss, OutputSwitch, Received,
    Rejections, Segment, TriggerEvidence, TriggerRequest, accounting::frame_losses,
    acquisition::WholeGroup, claim::Claim,
};
use cam_recorder_events::{HostNanos, SegmentRef};
use cam_recorder_model::SegmentWindow;
use cam_recorder_timing::{CaptureGroups, OtherCapture};
use std::{collections::VecDeque, sync::Arc};

/// An accepted segment that still belongs to the selector.
pub(crate) struct Capture<H> {
    pub recording_number: u64,
    pub identity: SegmentRef,
    window: SegmentWindow,
    trigger: Commit,
    pub acknowledgement: Progress,
    /// The first group and the last one that was observed for this segment. The
    /// last one is the boundary until then.
    first: Option<CaptureGroups>,
    last: CaptureGroups,
    /// When the last group was received, if one came after the boundary.
    pub last_received: Option<HostNanos>,
    /// The first group whose frames were cut.
    cut_from: u64,
    /// By camera, then by position.
    frames: Vec<Vec<Received<H>>>,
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
        history: VecDeque<WholeGroup<H>>,
    ) -> Self {
        let last = trigger.boundary.group.clone();
        let cameras = trigger.boundary.frame_ids.len();
        let total = window.total_frames() as usize;
        let mut capture = Self {
            recording_number,
            identity,
            window,
            trigger,
            acknowledgement: Progress::Committed,
            first: history.front().map(|(name, _)| name.clone()),
            last,
            last_received: None,
            cut_from: u64::MAX,
            frames: (0..cameras).map(|_| Vec::with_capacity(total)).collect(),
            ended: None,
        };
        for (_, frames) in history {
            capture.append(frames.into_iter().map(Some));
        }
        capture
    }

    fn append(&mut self, frames: impl IntoIterator<Item = Option<Received<H>>>) {
        for (camera, frame) in self.frames.iter_mut().zip(frames) {
            camera.extend(frame);
        }
    }

    /// A group without a camera has to be [`cut`](Self::cut) afterwards.
    pub fn push(&mut self, name: CaptureGroups, group: Group<H>) {
        self.first.get_or_insert_with(|| name.clone());
        self.last = name;
        self.last_received = group.received_ns();
        self.append(group.frames);
    }

    pub fn is_full(&self) -> bool {
        let total = self.window.total_frames() as usize;
        self.frames.iter().all(|frames| frames.len() == total)
    }

    /// The groups whose pairing has to be proven, if there are any.
    pub fn whole_groups(&self) -> Result<Option<CaptureGroups>, OtherCapture> {
        let groups = self.first.clone().map(|first| first.through(&self.last));
        Ok(groups
            .transpose()?
            .map(|groups| groups.before(self.cut_from)))
    }

    /// The number of the first group, or of the one that would be it.
    fn start(&self) -> u64 {
        let first = self.first.as_ref().map(|first| first.numbers().start);
        first.unwrap_or(self.last.numbers().end)
    }

    /// The group after the last one that was observed for the segment.
    pub fn end_group(&self) -> u64 {
        self.last.numbers().end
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
        let start = self.start();
        for (camera, frames) in self.frames.iter_mut().enumerate() {
            let usable = (start..)
                .take(frames.len())
                .take_while(|&group| is_usable(group, camera));
            let usable = usable.count();
            frames.truncate(usable);
        }
        self.cut_from = self.cut_from.min(first_group);
        self.end(cause);
    }

    pub fn end(&mut self, cause: &str) {
        if !self.is_full() {
            self.ended.get_or_insert_with(|| cause.into());
        }
    }

    /// The number of images of each camera.
    pub fn images(&self) -> impl Iterator<Item = u64> {
        let cameras = self.frames.iter();
        cameras.map(|frames| frames.iter().flatten().count() as u64)
    }

    /// What the frames themselves say against the segment.
    pub fn frame_losses(&self, camera_ids: &[String]) -> Vec<Loss> {
        let boundary_ids = &self.trigger.boundary.frame_ids;
        let boundary_is_outside = self.window.pre_trigger_frames() == 0;
        let cameras = camera_ids.iter().zip(&self.frames).zip(boundary_ids);
        let losses = cameras.flat_map(|((camera_id, frames), &id)| {
            let boundary = boundary_is_outside.then_some(id);
            frame_losses(camera_id, frames, boundary)
        });
        losses.collect()
    }

    /// Separates the images from what is needed to judge them.
    pub fn split(
        self,
        acknowledgement: Acknowledgement,
        camera_ids: &[String],
        rejections: Rejections,
        objections: Vec<String>,
    ) -> (Segment<H>, Claim) {
        let mut losses = self.frame_losses(camera_ids);
        let failure = acknowledgement.failure();
        losses.extend(failure.map(|failure| Loss::Acknowledgement { failure }));
        let start = self.start();
        let end_group = self.end_group();
        let claim = Claim {
            whole_groups: self.whole_groups(),
            kept: self
                .frames
                .iter()
                .map(|frames| start..start + frames.len() as u64)
                .collect(),
            end_group,
            losses,
            ended: self.ended,
            objections,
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
