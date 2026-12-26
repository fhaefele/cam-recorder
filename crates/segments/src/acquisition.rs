use crate::{Boundary, Frame, Group, InvalidGroup, fault::ReportedFault, pairing::Pairing};
use cam_recorder_events::{Fault, HostNanos};
use cam_recorder_model::SegmentWindow;
use cam_recorder_timing::{CameraTiming, FrameRate};
use std::collections::VecDeque;

/// What one start of the pulses depends on. The rate and the timings are those
/// read back from the hardware.
#[derive(Clone, Debug, PartialEq)]
pub struct AcquisitionSettings {
    pub window: SegmentWindow,
    pub frame_rate: FrameRate,
    /// One entry per camera, in the order given to the selector.
    pub cameras: Vec<CameraTiming>,
}

/// The acquisition between a start and a stop of the pulses.
pub(crate) struct Acquisition<H> {
    pub window: SegmentWindow,
    /// A fault ended the use of its frames. They are still counted and judged,
    /// because that can prove the groups before the fault.
    pub failed: bool,
    next_group: u64,
    /// Identifier and receive time of the last frame of each camera.
    last_frames: Vec<Option<(u64, HostNanos)>>,
    /// The newest group, if it is complete.
    pub boundary: Option<Boundary>,
    /// The pre-trigger window, never more than it needs. Its groups are complete,
    /// because a damaged one closes admission.
    history: VecDeque<Vec<Frame<H>>>,
    pub evidence: Evidence,
}

/// Everything that speaks for or against the segments of an acquisition.
pub(crate) struct Evidence {
    pub pairing: Pairing,
    pub faults: Vec<ReportedFault>,
}

impl<H> Acquisition<H> {
    /// # Panics
    ///
    /// If the settings are not those of this number of cameras.
    pub fn new(cameras: usize, settings: &AcquisitionSettings) -> Self {
        assert_eq!(
            settings.cameras.len(),
            cameras,
            "every camera has its own timing"
        );
        Self {
            window: settings.window,
            failed: false,
            next_group: 0,
            last_frames: vec![None; cameras],
            boundary: None,
            history: VecDeque::new(),
            evidence: Evidence {
                pairing: Pairing::new(settings.frame_rate, &settings.cameras),
                faults: Vec::new(),
            },
        }
    }

    /// Whether its frames can become part of a segment.
    pub fn is_usable(&self) -> bool {
        !self.failed && !self.evidence.pairing.has_ended()
    }

    /// Whether a group follows the ones before it.
    pub fn check(&self, group: &Group<H>) -> Result<(), InvalidGroup> {
        if group.index != self.next_group {
            return Err(InvalidGroup::Index {
                expected: self.next_group,
                actual: group.index,
            });
        }
        if group.frames.len() != self.last_frames.len() {
            return Err(InvalidGroup::CameraCount {
                expected: self.last_frames.len(),
                actual: group.frames.len(),
            });
        }
        let mut pairs = group.frames.iter().zip(&self.last_frames);
        let is_old = |(frame, last): (&Option<Frame<H>>, &Option<(u64, HostNanos)>)| {
            let times = frame.as_ref().zip(*last);
            times.is_some_and(|(frame, (_, last))| frame.received_ns <= last)
        };
        match pairs.position(is_old) {
            Some(camera) => Err(InvalidGroup::ReceiveTime { camera }),
            None => Ok(()),
        }
    }

    /// Counts a group that was checked.
    pub fn advance(&mut self, group: &Group<H>) {
        for (last, frame) in self.last_frames.iter_mut().zip(&group.frames) {
            if let Some(frame) = frame {
                *last = Some((frame.frame_id, frame.received_ns));
            }
        }
        self.next_group += 1;
        self.boundary = Boundary::of(group);
    }

    pub fn last_frame_ids(&self) -> Vec<Option<u64>> {
        let ids = self.last_frames.iter().map(|last| last.map(|(id, _)| id));
        ids.collect()
    }

    /// Keeps a group for the pre-trigger window of the next segment.
    pub fn remember(&mut self, group: Group<H>) {
        let limit = self.window.pre_trigger_frames() as usize;
        if limit == 0 || group.index < self.evidence.pairing.first_recordable_group() {
            return;
        }
        // An image is released before the next one is kept.
        while self.history.len() >= limit {
            self.history.pop_front();
        }
        self.history
            .push_back(group.frames.into_iter().flatten().collect());
    }

    pub fn take_history(&mut self) -> VecDeque<Vec<Frame<H>>> {
        std::mem::take(&mut self.history)
    }

    /// Whether the next group can hold Trigger Frames.
    pub fn is_ready(&self) -> bool {
        self.is_usable()
            && self.next_group >= self.evidence.pairing.first_recordable_group()
            && self.history.len() == self.window.pre_trigger_frames() as usize
    }
}

impl Evidence {
    /// Returns whether the fault is new.
    pub fn add(&mut self, fault: Fault, first_group: u64) -> bool {
        let mut known = self.faults.iter_mut();
        if let Some(known) = known.find(|known| known.fault == fault) {
            known.first_group = known.first_group.min(first_group);
            return false;
        }
        self.faults.push(ReportedFault { fault, first_group });
        true
    }
}
