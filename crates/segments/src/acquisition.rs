use crate::{
    Boundary, Group, Received,
    fault::{FrameFault, ReportedFault, missing_cameras},
    group::{Facts, InvalidGroup, LastFrame},
    pairing::{JudgedGroup, Pairing},
};
use cam_recorder_events::{Fault, HostNanos};
use cam_recorder_model::SegmentWindow;
use cam_recorder_timing::{
    CameraTiming, CaptureGroups, CaptureId, FrameRate, OtherCapture, QuietBoundary, Unsettled,
    WrongBoundary,
};
use std::collections::VecDeque;

/// What one start of the pulses depends on. The rate and the timings are those
/// read back from the hardware.
#[derive(Debug)]
pub struct AcquisitionStart {
    /// Names this start. Every group and every reading has to name it too, and
    /// it must never be used again.
    pub capture: CaptureId,
    pub window: SegmentWindow,
    pub frame_rate: FrameRate,
    /// One entry per camera, in the order given to the selector.
    pub cameras: Vec<CameraTiming>,
    /// The counts directly before the pulses start.
    pub baseline: QuietBoundary,
    /// A time before the later reading of `baseline`.
    pub baseline_read: HostNanos,
}

/// Why there are no counts at the end of an acquisition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoFinalCounts {
    Unsettled(Unsettled),
    /// The counters could not be read, or their values are not final.
    Failed {
        capture: CaptureId,
        error: String,
    },
}

impl From<Unsettled> for NoFinalCounts {
    fn from(unsettled: Unsettled) -> Self {
        Self::Unsettled(unsettled)
    }
}

/// The acquisition between a start and a stop of the pulses.
pub(crate) struct Acquisition<H> {
    pub window: SegmentWindow,
    /// A fault ended the use of its frames. They are still counted and judged,
    /// because that can prove the groups before the fault.
    pub failed: bool,
    /// Camera tuning has begun since the start, so the cameras may have other settings by
    /// now.
    pub outdated: bool,
    received_groups: u64,
    /// By camera.
    last_frames: Vec<LastFrame>,
    /// The newest group, if it is complete.
    pub boundary: Option<Boundary>,
    /// The pre-trigger window, never more than it needs. Its groups are complete,
    /// because a damaged one closes admission.
    history: VecDeque<WholeGroup<H>>,
    pub evidence: Evidence,
}

/// A group with a frame of every camera.
pub(crate) type WholeGroup<H> = (CaptureGroups, Vec<Received<H>>);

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
///
/// Later ones are worse.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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
    pub fn new(cameras: usize, start: AcquisitionStart) -> Result<Self, WrongBoundary> {
        assert_eq!(
            start.cameras.len(),
            cameras,
            "every camera has its own timing"
        );
        Ok(Self {
            window: start.window,
            failed: false,
            outdated: false,
            received_groups: 0,
            last_frames: vec![LastFrame::default(); cameras],
            boundary: None,
            history: VecDeque::new(),
            evidence: Evidence {
                pairing: Pairing::begin(start)?,
                frame_faults: Vec::new(),
                faults: Vec::new(),
            },
        })
    }

    pub const fn received_groups(&self) -> u64 {
        self.received_groups
    }

    /// Whether its frames can become part of a segment.
    pub fn is_usable(&self) -> bool {
        !self.failed && !self.evidence.pairing.has_ended()
    }

    /// Whether its frames can become part of a segment that does not exist yet.
    pub fn serves_new_segments(&self) -> bool {
        !self.failed && !self.outdated && self.evidence.pairing.is_running()
    }

    /// Counts, names and judges the next group. Returns what speaks against it.
    ///
    /// Every frame counts in the pairing, whatever happened before. Its faults are
    /// only of interest while frames are used.
    pub fn assess(
        &mut self,
        group: &Group<H>,
        camera_ids: &[String],
    ) -> Result<(CaptureGroups, Option<Findings>), OtherCapture> {
        let is_usable = self.is_usable();
        let invalid = self.check(group);
        let pairing = &mut self.evidence.pairing;
        let judged = pairing.observe(group, invalid.as_ref(), &self.last_frames, camera_ids)?;
        let JudgedGroup {
            name,
            end,
            untimed,
            contradiction,
        } = judged;
        let index = name.numbers().start;
        let mut findings = Findings {
            faults: Vec::new(),
            cuts: Vec::new(),
            rest: Rest::Fits,
        };
        if let Some(end) = end {
            findings.cuts.push((end.first_group, end.on_time));
            if let Some(fault) = end.fault {
                self.report(&mut findings, fault, end.first_group, Rest::Useless);
            }
        }
        if let Some(fault) = contradiction {
            findings.rest = Rest::Useless;
            findings.faults.push(fault);
        }
        if is_usable {
            if let Some(invalid) = invalid {
                let fault = invalid.to_fault(camera_ids);
                self.report(&mut findings, fault, index, Rest::Impossible);
                findings.cuts.push((index, Vec::new()));
            }
            self.judge_frames(group, index, untimed, camera_ids, &mut findings);
        }
        self.advance(group, &name);
        Ok((name, (!findings.faults.is_empty()).then_some(findings)))
    }

    /// What the frames show without the pairing check.
    fn judge_frames(
        &mut self,
        group: &Group<H>,
        index: u64,
        untimed: Vec<Fault>,
        camera_ids: &[String],
        findings: &mut Findings,
    ) {
        if group.frames.len() != camera_ids.len() {
            // Nobody knows which cameras these frames are from.
            return;
        }
        let missing = missing_cameras(group, camera_ids);
        let faults: Vec<_> = missing.into_iter().chain(untimed).collect();
        if !faults.is_empty() && findings.cuts.is_empty() {
            // The pairing check says nothing about the other frames.
            findings.cuts.push((index, Vec::new()));
        }
        for fault in faults {
            self.report(findings, fault, index, Rest::Useless);
        }
        let lost = FrameFault::find(group, index, &self.last_frames);
        if !lost.is_empty() {
            findings.cuts.push((index, Vec::new()));
            let faults = lost.iter().map(|fault| fault.to_fault(camera_ids));
            findings.faults.extend(faults);
            self.evidence.frame_faults.extend(lost);
        }
    }

    fn report(&mut self, findings: &mut Findings, fault: Fault, first_group: u64, rest: Rest) {
        findings.rest = findings.rest.max(rest);
        findings.faults.push(fault.clone());
        self.evidence.add(fault, first_group);
    }

    /// Why a group cannot follow the ones before it.
    fn check(&self, group: &Group<H>) -> Option<InvalidGroup> {
        if group.frames.len() != self.last_frames.len() {
            return Some(InvalidGroup::CameraCount {
                expected: self.last_frames.len(),
                actual: group.frames.len(),
            });
        }
        let pairs = group.frames.iter().zip(&self.last_frames).enumerate();
        let is_old = pairs.filter(|(_, (frame, last))| {
            let time = frame
                .as_ref()
                .and_then(|frame| Facts::of(frame).received_ns);
            time.zip(last.received_ns)
                .is_some_and(|(time, last)| time <= last)
        });
        let cameras: Vec<_> = is_old.map(|(camera, _)| camera).collect();
        (!cameras.is_empty()).then_some(InvalidGroup::ReceiveTime { cameras })
    }

    fn advance(&mut self, group: &Group<H>, name: &CaptureGroups) {
        self.received_groups = name.numbers().end;
        self.boundary = None;
        if group.frames.len() != self.last_frames.len() {
            return;
        }
        for (last, frame) in self.last_frames.iter_mut().zip(&group.frames) {
            if let Some(frame) = frame {
                last.follow(Facts::of(frame));
            }
        }
        self.boundary = Boundary::of(group, name);
    }

    /// Keeps a group for the pre-trigger window of the next segment.
    pub fn remember(&mut self, name: CaptureGroups, group: Group<H>) {
        let limit = self.window.pre_trigger_frames() as usize;
        if limit == 0 || name.numbers().start < self.evidence.pairing.first_recordable_group() {
            return;
        }
        // An image is released before the next one is kept.
        while self.history.len() >= limit {
            self.history.pop_front();
        }
        self.history
            .push_back((name, group.frames.into_iter().flatten().collect()));
    }

    pub fn take_history(&mut self) -> VecDeque<WholeGroup<H>> {
        std::mem::take(&mut self.history)
    }

    /// Whether the next group can hold Trigger Frames.
    pub fn is_ready(&self) -> bool {
        self.serves_new_segments()
            && self.received_groups >= self.evidence.pairing.first_recordable_group()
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
