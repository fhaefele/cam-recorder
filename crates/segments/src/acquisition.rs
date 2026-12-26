use crate::{
    Boundary, Frame, Group,
    fault::{FrameFault, ReportedFault, missing_cameras},
    group::InvalidGroup,
    pairing::Pairing,
};
use cam_recorder_events::{Fault, FaultEvidence, HostNanos};
use cam_recorder_model::SegmentWindow;
use cam_recorder_timing::{CameraTiming, FrameRate, QuietBoundary, WrongBaseline};
use std::collections::VecDeque;

/// What one start of the pulses depends on. The rate and the timings are those
/// read back from the hardware.
#[derive(Debug)]
pub struct AcquisitionStart {
    pub window: SegmentWindow,
    pub frame_rate: FrameRate,
    /// One entry per camera, in the order given to the selector.
    pub cameras: Vec<CameraTiming>,
    /// The counts directly before the pulses start.
    pub baseline: QuietBoundary,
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
    /// In the order of the groups.
    pub frame_faults: Vec<FrameFault>,
    pub faults: Vec<ReportedFault>,
}

/// What a group changes.
pub(crate) struct Findings {
    pub faults: Vec<Fault>,
    /// The first group whose frames cannot all be used, and the frames of it and
    /// later ones that can be used nevertheless.
    pub cuts: Vec<(u64, Vec<Vec<bool>>)>,
    pub rest: Rest,
}

/// What the frames after a fault are worth.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rest {
    /// Every camera delivers a frame for every group, and nothing shows that they
    /// belong to different Frame Triggers.
    Fits,
    /// A window with them would have holes or shifted frames.
    Useless,
    /// The session itself has failed.
    Impossible,
}

impl<H> Acquisition<H> {
    /// # Panics
    ///
    /// If there is no camera, or not one timing per camera.
    pub fn new(cameras: usize, start: AcquisitionStart) -> Result<Self, WrongBaseline> {
        assert_eq!(
            start.cameras.len(),
            cameras,
            "every camera has its own timing"
        );
        Ok(Self {
            window: start.window,
            failed: false,
            next_group: 0,
            last_frames: vec![None; cameras],
            boundary: None,
            history: VecDeque::new(),
            evidence: Evidence {
                pairing: Pairing::begin(start)?,
                frame_faults: Vec::new(),
                faults: Vec::new(),
            },
        })
    }

    pub const fn next_group(&self) -> u64 {
        self.next_group
    }

    /// Whether its frames can become part of a segment.
    pub fn is_usable(&self) -> bool {
        !self.failed && !self.evidence.pairing.has_ended()
    }

    /// Counts and judges the next group. Returns what speaks against it.
    ///
    /// Every frame counts in the pairing, whatever happened before. Its faults are
    /// only of interest while frames are used.
    pub fn assess(&mut self, group: &Group<H>, camera_ids: &[String]) -> Option<Findings> {
        let index = self.next_group;
        let is_usable = self.is_usable();
        let invalid = is_usable.then(|| self.check(group).err()).flatten();
        // Frames of an unknown camera cannot be counted.
        let has_all = group.frames.len() == self.last_frames.len();
        let pairing_end = has_all
            .then(|| self.evidence.pairing.observe(group, camera_ids))
            .flatten();
        let mut findings = Findings {
            faults: Vec::new(),
            cuts: Vec::new(),
            rest: Rest::Fits,
        };
        if let Some(end) = pairing_end {
            findings.cuts.push((end.first_group, end.on_time));
            if let Some(fault) = end.fault {
                findings.rest = Rest::Useless;
                findings.faults.push(fault.clone());
                self.evidence.add(fault, end.first_group);
            }
        }
        if let Some(invalid) = invalid {
            findings.rest = Rest::Impossible;
            findings.cuts.push((index, Vec::new()));
            let fault = Fault {
                reason: invalid.to_string(),
                evidence: FaultEvidence::InvalidObservation {},
            };
            findings.faults.push(fault.clone());
            self.evidence.add(fault, index);
        } else if is_usable {
            if let Some(fault) = missing_cameras(group, camera_ids) {
                findings.rest = Rest::Useless;
                if findings.cuts.is_empty() {
                    // Nothing is known about the frames that did come.
                    findings.cuts.push((index, Vec::new()));
                }
                findings.faults.push(fault.clone());
                self.evidence.add(fault, index);
            }
            let previous = self.last_frames.iter().map(|last| last.map(|(id, _)| id));
            let lost = FrameFault::find(group, index, &previous.collect::<Vec<_>>());
            if !lost.is_empty() {
                findings.cuts.push((index, Vec::new()));
                findings
                    .faults
                    .extend(lost.iter().map(|fault| fault.to_fault(camera_ids)));
                self.evidence.frame_faults.extend(lost);
            }
        }
        self.advance(group);
        (!findings.faults.is_empty()).then_some(findings)
    }

    /// Whether a group follows the ones before it.
    fn check(&self, group: &Group<H>) -> Result<(), InvalidGroup> {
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
        if pairs.any(is_old) {
            return Err(InvalidGroup::ReceiveTime);
        }
        Ok(())
    }

    fn advance(&mut self, group: &Group<H>) {
        for (last, frame) in self.last_frames.iter_mut().zip(&group.frames) {
            if let Some(frame) = frame {
                *last = Some((frame.frame_id, frame.received_ns));
            }
        }
        self.next_group += 1;
        self.boundary = Boundary::of(group);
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
    /// Returns whether the fault is new. An identical one counts from the earlier
    /// group.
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
