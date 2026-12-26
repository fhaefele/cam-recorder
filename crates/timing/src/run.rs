use std::{fmt, time::Duration};

use crate::{
    AuditDecision, CameraTiming, CaptureGroups, CaptureId, Delivery, FrameRate, GroupStatus,
    Inconclusive, OtherCapture, PairingFault, PairingMonitor, PulseCountError, QuietBoundary,
    Refused, Unsettled, pulses::PulseAudit,
};

/// What is known now about the pairing of a recorded segment.
///
/// The answer can change. The comparison at the stop may refute a segment that
/// its timestamps had proven, so ask again immediately before publishing. The
/// verdict is final only for a segment that has been published.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum SegmentProof {
    /// Nothing speaks against publishing the segment as valid at this moment.
    Proven,
    /// Neither proven nor refuted. Wait for the next group or for the audit at
    /// the stop. If neither comes, the segment is not valid.
    Open,
    /// The segment must not be published as valid.
    Refuted,
}

/// The groups cannot be those of a segment of this run, so there is nothing to judge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidSegment {
    OtherCapture(OtherCapture),
    Empty,
    /// The segment contains groups from before the expected time was known.
    Settling,
}

impl fmt::Display for InvalidSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OtherCapture(other) => other.fmt(f),
            Self::Empty => f.write_str("the segment has no groups"),
            Self::Settling => {
                f.write_str("the segment contains groups that were received while settling")
            }
        }
    }
}

impl std::error::Error for InvalidSegment {}

/// The baseline cannot be the one of this run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WrongBaseline {
    OtherCapture(OtherCapture),
    /// It does not count the frames of exactly the cameras of the run, so their frames
    /// could never be compared with the pulses.
    OtherCameras {
        counted_cameras: usize,
        cameras: usize,
    },
}

impl fmt::Display for WrongBaseline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OtherCapture(other) => other.fmt(f),
            Self::OtherCameras {
                counted_cameras,
                cameras,
            } => write!(
                f,
                "the frame counts before the start are for {counted_cameras} cameras, not for {cameras}"
            ),
        }
    }
}

impl std::error::Error for WrongBaseline {}

/// A group that a [`PulseRun`] has taken.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub struct ReceivedGroup {
    /// Names the group when a segment with it is [judged](PulseRun::judge).
    pub group: CaptureGroups,
    pub status: Result<GroupStatus, PairingFault>,
}

/// Everything that is known about the frames between one start of the pulses and
/// their stop.
///
/// It owns the [`PairingMonitor`] and the comparison of pulses and frames. It is the
/// only place that decides whether the pairing of a recorded segment may be called
/// valid. Begin a new run for every start.
///
/// Evidence of two runs cannot be mixed: every group and every reading names the
/// [`CaptureId`] of the start that it belongs to, and so do the [groups](CaptureGroups) of a
/// segment. Anything that names another one is refused and changes nothing, so a caller can
/// drop it and go on.
///
/// ```compile_fail,E0382
/// # use cam_recorder_timing::{CameraTiming, CaptureId, FrameRate, PulseRun, QuietBoundary};
/// # use std::time::Duration;
/// # fn reuse(rate: FrameRate, cameras: &[CameraTiming], mut run: PulseRun, end: QuietBoundary) {
/// run.stop(Ok(end), Duration::from_secs(1));
/// // The previous end does not know the pulses that were generated since.
/// let next = PulseRun::begin(CaptureId(2), rate, cameras, end);
/// # }
/// ```
pub struct PulseRun {
    capture: CaptureId,
    pairing: PairingMonitor,
    pulses: PulseAudit,
    audit: Option<AuditDecision>,
    /// Groups that were passed on, also after a fault.
    received: u64,
    /// Frames of each camera in them.
    observed: Vec<u64>,
}

impl PulseRun {
    /// Call it for the start that `capture` names, directly before the pulses start.
    /// `baseline` is read after the driver was opened, because opening it generates pulses
    /// that no camera answers.
    ///
    /// # Panics
    ///
    /// If `cameras` is empty.
    pub fn begin(
        capture: CaptureId,
        rate: FrameRate,
        cameras: &[CameraTiming],
        baseline: QuietBoundary,
    ) -> Result<Self, WrongBaseline> {
        let pairing = PairingMonitor::new(rate, cameras);
        let (counted_cameras, cameras) = (baseline.camera_count(), cameras.len());
        let own = capture.accept(baseline.capture());
        own.map_err(WrongBaseline::OtherCapture)?;
        if counted_cameras != cameras {
            return Err(WrongBaseline::OtherCameras {
                counted_cameras,
                cameras,
            });
        }
        Ok(Self {
            capture,
            pairing,
            pulses: PulseAudit::begin(rate, baseline),
            audit: None,
            received: 0,
            observed: vec![0; cameras],
        })
    }

    /// Judges the next group, see [`PairingMonitor::observe`].
    ///
    /// The group is counted and named even if it shows a fault.
    ///
    /// # Panics
    ///
    /// If `deliveries` does not have one entry per camera.
    pub fn observe(
        &mut self,
        capture: CaptureId,
        deliveries: &[Option<Delivery>],
    ) -> Result<ReceivedGroup, OtherCapture> {
        self.capture.accept(capture)?;
        let group = CaptureGroups::one(self.capture, self.received);
        self.received += 1;
        let status = self.pairing.observe(deliveries);
        for (observed, delivery) in self.observed.iter_mut().zip(deliveries) {
            *observed += u64::from(delivery.is_some());
        }
        Ok(ReceivedGroup { group, status })
    }

    /// Follows the pulse counter while pulses are generated, so that no wrap is
    /// missed. `elapsed` is the time since the previous reading or the baseline.
    /// It must not be understated.
    ///
    /// Returns the pulses since the baseline. After an error the comparison at the
    /// stop can only be inconclusive.
    pub fn sample_pulses(
        &mut self,
        capture: CaptureId,
        pulse_count: u64,
        elapsed: Duration,
    ) -> Result<u64, Refused<PulseCountError>> {
        self.capture.accept(capture)?;
        let pulses = self.pulses.sample(pulse_count, elapsed);
        pulses.map_err(Refused::Failed)
    }

    /// Compares pulses and frames at the stop. `elapsed` counts from the last
    /// sample to the end boundary.
    ///
    /// The first boundary decides and a second one changes nothing. If
    /// [`QuietBoundary::settled`] fails, read again and repeat it until the program
    /// gives up, and only then pass its error on. A boundary that is reached after all
    /// still decides.
    pub fn stop(
        &mut self,
        end: Result<QuietBoundary, Unsettled>,
        elapsed: Duration,
    ) -> Result<&AuditDecision, OtherCapture> {
        if let Ok(end) = &end {
            self.capture.accept(end.capture())?;
        }
        let decided = self.audit.take().filter(|audit| {
            !matches!(
                audit,
                AuditDecision::Inconclusive(Inconclusive::Unsettled(_))
            )
        });
        let audit = decided.unwrap_or_else(|| self.pulses.finish(end, elapsed));
        Ok(self.audit.insert(audit))
    }

    /// What the timestamps say.
    pub const fn pairing(&self) -> &PairingMonitor {
        &self.pairing
    }

    /// The comparison at the stop, if it has taken place.
    pub const fn audit(&self) -> Option<&AuditDecision> {
        self.audit.as_ref()
    }

    /// Whether the counts at the stop contradict what the frames say. That is an
    /// integrity fault of its own. It also casts doubt on segments of this run that are
    /// already published.
    ///
    /// It is a contradiction if
    ///
    /// - the readings at the baseline and at the stop count fewer frames of a camera than
    ///   the run has observed, or
    /// - no number of pulses fits the frames of all cameras. Each camera may miss as many
    ///   frames as the fault states in [`missing`](PairingFault::missing), and without a
    ///   range there or without a fault none.
    ///
    /// If the counter may have [wrapped unnoticed](PulseCountError::AmbiguousGap), every
    /// number of wraps is tried. If the number of pulses is unknown, the cameras are only
    /// compared with each other. If a fault has taken the proof of confirmed groups away,
    /// no frame may be missing, because the skip may have come before them.
    pub fn has_contradiction(&self) -> bool {
        let fault = self.pairing.fault();
        let lost_proof = fault.is_some_and(|fault| !fault.keeps_confirmed);
        let must_agree = lost_proof && !self.pairing.confirmed().is_empty();
        self.pulses.contradicts(&self.observed, fault, must_agree)
    }

    /// Decides about the segment with these groups of this run.
    ///
    /// - A fault inside the segment or before it refutes it.
    /// - A [contradiction](Self::has_contradiction) between counts and timestamps
    ///   refutes it, even if its groups are confirmed.
    /// - A comparison that agrees about the whole run proves all other groups.
    /// - Confirmed groups are proven, unless a later fault
    ///   [takes their proof away](PairingFault::keeps_confirmed).
    pub fn judge(&self, segment: &CaptureGroups) -> Result<SegmentProof, InvalidSegment> {
        let own = self.capture.accept(segment.capture());
        own.map_err(InvalidSegment::OtherCapture)?;
        let groups = segment.numbers();
        let pairing = &self.pairing;
        if groups.is_empty() {
            return Err(InvalidSegment::Empty);
        }
        if groups.start < pairing.confirmed().start {
            return Err(InvalidSegment::Settling);
        }
        let fault = pairing.fault();
        if fault.is_some_and(|fault| groups.end > fault.first_group()) {
            return Ok(SegmentProof::Refuted);
        }
        if self.has_contradiction() {
            return Ok(SegmentProof::Refuted);
        }
        // The monitor stops counting at a fault, but pulses and frames go on.
        let agreed = self.audit.as_ref().is_some_and(|audit| {
            matches!(*audit, AuditDecision::Agreed { pulses }
                if pulses == pairing.received_groups()
                    || fault.is_some() && pulses > pairing.received_groups())
        });
        let confirmed = groups.end <= pairing.confirmed().end
            && fault.is_none_or(|fault| fault.keeps_confirmed);
        Ok(if agreed || confirmed {
            SegmentProof::Proven
        } else {
            SegmentProof::Open
        })
    }
}
