use std::{fmt, ops::Range, time::Duration};

use crate::{
    AuditDecision, CameraTiming, Delivery, FrameRate, GroupStatus, PairingFault, PairingMonitor,
    PulseCountError, QuietBoundary, Unsettled, pulses::PulseAudit,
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

/// The groups cannot be those of a segment, so there is nothing to judge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidSegment {
    Empty,
    /// The segment contains groups from before the expected time was known.
    Settling,
    /// The monitor has not seen all groups of the segment.
    NotReceived,
}

impl fmt::Display for InvalidSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "the segment has no groups",
            Self::Settling => "the segment contains groups that were received while settling",
            Self::NotReceived => "the segment contains groups that were not received",
        })
    }
}

impl std::error::Error for InvalidSegment {}

/// The baseline does not count the frames of exactly the cameras of the run, so
/// their frames could never be compared with the pulses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WrongBaseline {
    pub counted_cameras: usize,
    pub cameras: usize,
}

impl fmt::Display for WrongBaseline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            counted_cameras,
            cameras,
        } = self;
        write!(
            f,
            "the frame counts before the start are for {counted_cameras} cameras, not for {cameras}"
        )
    }
}

impl std::error::Error for WrongBaseline {}

/// Everything that is known about the frames between one start of the pulses and
/// their stop.
///
/// It owns the [`PairingMonitor`] and the comparison of pulses and frames, so that
/// the evidence of two runs cannot be mixed. It is the only place that decides
/// whether the pairing of a recorded segment may be called valid. Begin a new run
/// for every start.
///
/// ```compile_fail,E0382
/// # use cam_recorder_timing::{CameraTiming, FrameRate, PulseRun, QuietBoundary};
/// # use std::time::Duration;
/// # fn reuse(rate: FrameRate, cameras: &[CameraTiming], mut run: PulseRun, end: QuietBoundary) {
/// run.stop(Ok(end), Duration::from_secs(1));
/// // The previous end does not know the pulses that were generated since.
/// let next = PulseRun::begin(rate, cameras, end);
/// # }
/// ```
pub struct PulseRun {
    pairing: PairingMonitor,
    pulses: PulseAudit,
    audit: Option<AuditDecision>,
    /// Frames of each camera that were passed on, also after a fault.
    observed: Vec<u64>,
}

impl PulseRun {
    /// Call it directly before the pulses start. `baseline` is read after the
    /// driver was opened, because opening it generates pulses that no camera
    /// answers.
    ///
    /// # Panics
    ///
    /// If `cameras` is empty.
    pub fn begin(
        rate: FrameRate,
        cameras: &[CameraTiming],
        baseline: QuietBoundary,
    ) -> Result<Self, WrongBaseline> {
        let pairing = PairingMonitor::new(rate, cameras);
        let (counted_cameras, cameras) = (baseline.camera_count(), cameras.len());
        if counted_cameras != cameras {
            return Err(WrongBaseline {
                counted_cameras,
                cameras,
            });
        }
        Ok(Self {
            pairing,
            pulses: PulseAudit::begin(rate, baseline),
            audit: None,
            observed: vec![0; cameras],
        })
    }

    /// Judges the next group, see [`PairingMonitor::observe`].
    ///
    /// # Panics
    ///
    /// If `deliveries` does not have one entry per camera.
    pub fn observe(
        &mut self,
        deliveries: &[Option<Delivery>],
    ) -> Result<GroupStatus, PairingFault> {
        let status = self.pairing.observe(deliveries);
        for (observed, delivery) in self.observed.iter_mut().zip(deliveries) {
            *observed += u64::from(delivery.is_some());
        }
        status
    }

    /// Follows the pulse counter while pulses are generated, so that no wrap is
    /// missed. `elapsed` is the time since the previous reading or the baseline.
    /// It must not be understated.
    ///
    /// Returns the pulses since the baseline. After an error the comparison at the
    /// stop can only be inconclusive.
    pub fn sample_pulses(
        &mut self,
        pulse_count: u64,
        elapsed: Duration,
    ) -> Result<u64, PulseCountError> {
        self.pulses.sample(pulse_count, elapsed)
    }

    /// Compares pulses and frames at the stop. `elapsed` counts from the last
    /// sample to the end boundary.
    ///
    /// The first call decides and a second one changes nothing. So if
    /// [`QuietBoundary::settled`] fails, read again and repeat it until the program
    /// gives up. Only then pass its error on.
    pub fn stop(
        &mut self,
        end: Result<QuietBoundary, Unsettled>,
        elapsed: Duration,
    ) -> &AuditDecision {
        self.audit
            .get_or_insert_with(|| self.pulses.finish(end, elapsed))
    }

    /// What the timestamps say.
    pub const fn pairing(&self) -> &PairingMonitor {
        &self.pairing
    }

    /// The comparison at the stop, if it has taken place.
    pub const fn audit(&self) -> Option<&AuditDecision> {
        self.audit.as_ref()
    }

    /// Whether the counts contradict what the timestamps say. That is an integrity
    /// fault of its own. It also casts doubt on segments of this run that are
    /// already published. See [`AuditDecision`] for what contradicts. It is also a
    /// contradiction if the readings at the baseline and at the stop count fewer
    /// frames of a camera than the run has observed.
    pub fn has_contradiction(&self) -> bool {
        let audit = self.audit.as_ref();
        audit.is_some_and(|audit| audit.contradicts(self.pairing.fault()))
            || self.pulses.misses_observed_frames(&self.observed)
    }

    /// Decides about the segment with these groups, counted from the start of the
    /// pulses.
    ///
    /// - A fault inside the segment or before it refutes it.
    /// - A [contradiction](Self::has_contradiction) between counts and timestamps
    ///   refutes it, even if its groups are confirmed.
    /// - A comparison that agrees about the whole run proves all other groups.
    /// - Confirmed groups are proven, unless a later fault
    ///   [takes their proof away](PairingFault::keeps_confirmed).
    pub fn judge(&self, groups: Range<u64>) -> Result<SegmentProof, InvalidSegment> {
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
        if groups.end > pairing.received_groups() {
            return Err(InvalidSegment::NotReceived);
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
