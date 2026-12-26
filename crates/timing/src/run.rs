use std::{
    fmt,
    ops::Range,
    time::{Duration, Instant},
};

use crate::{
    AuditDecision, CameraTiming, Delivery, FrameRate, GroupStatus, PairingFault, PairingMonitor,
    PulseCountError, QuietBoundary, Unsettled, comparison::RunningComparison, pulses::PulseAudit,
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

/// One reading of the pulse counter while pulses are generated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PulseReading {
    /// Raw pulse count of the camera that owns the generator.
    pub pulse_count: u64,
    /// A time before the counter was read.
    pub began: Instant,
    /// A time after the counter was read.
    pub ended: Instant,
}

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
/// # use std::time::Instant;
/// # fn reuse(rate: FrameRate, cameras: &[CameraTiming], mut run: PulseRun, end: QuietBoundary) {
/// run.stop(Ok(end), Instant::now());
/// // The previous end does not know the pulses that were generated since.
/// let next = PulseRun::begin(rate, cameras, end, Instant::now());
/// # }
/// ```
pub struct PulseRun {
    pairing: PairingMonitor,
    pulses: PulseAudit,
    audit: Option<AuditDecision>,
    running: RunningComparison,
    /// Before the counter was last read.
    last_read: Instant,
}

impl PulseRun {
    /// Call it directly before the pulses start. `baseline` is read after the
    /// driver was opened, because opening it generates pulses that no camera
    /// answers. `read` is a time before its later reading.
    ///
    /// # Panics
    ///
    /// If `cameras` is empty.
    pub fn begin(
        rate: FrameRate,
        cameras: &[CameraTiming],
        baseline: QuietBoundary,
        read: Instant,
    ) -> Self {
        Self {
            pairing: PairingMonitor::new(rate, cameras),
            pulses: PulseAudit::begin(rate, baseline),
            audit: None,
            running: RunningComparison::new(rate, cameras),
            last_read: read,
        }
    }

    /// Judges the next group, see [`PairingMonitor::observe`]. `received` is a time
    /// after the last of its frames was taken from the driver.
    ///
    /// # Panics
    ///
    /// If `deliveries` does not have one entry per camera.
    pub fn observe(
        &mut self,
        deliveries: &[Option<Delivery>],
        received: Instant,
    ) -> Result<GroupStatus, PairingFault> {
        let status = self.pairing.observe(deliveries)?;
        // A group without a fault has a timestamp for every camera.
        let ended = deliveries.iter().map(|frame| frame.as_ref()?.timestamp_ns);
        if let Some(ended_ns) = ended.collect() {
            self.running.observe(status.group, ended_ns, received);
        }
        Ok(status)
    }

    /// Compares a reading of the pulse counter with the frames. Pass the readings in
    /// the order in which they were taken. It does not matter whether groups that
    /// were received later have already been observed.
    ///
    /// Pass only readings that began before the program told the generator to stop.
    /// Later ones find no new pulse for another reason, and could prove a wrong group
    /// or refute a right one.
    ///
    /// Returns the pulses since the baseline. After an error no later reading counts,
    /// and the comparison at the stop can only be inconclusive.
    pub fn read_pulses(&mut self, reading: PulseReading) -> Result<u64, PulseCountError> {
        let elapsed = reading.ended.saturating_duration_since(self.last_read);
        self.last_read = reading.began;
        let pulses = self.pulses.sample(reading.pulse_count, elapsed)?;
        self.running.read(pulses, reading.began);
        Ok(pulses)
    }

    /// How long to wait between two readings.
    pub fn reading_interval(rate: FrameRate) -> Duration {
        RunningComparison::reading_interval(rate)
    }

    /// Compares pulses and frames at the stop. `read` is a time after the end
    /// boundary was read. A second call changes nothing.
    pub fn stop(&mut self, end: Result<QuietBoundary, Unsettled>, read: Instant) -> &AuditDecision {
        let elapsed = read.saturating_duration_since(self.last_read);
        let cameras = self.pairing.camera_count();
        self.audit
            .get_or_insert_with(|| self.pulses.finish(end, elapsed, cameras))
    }

    /// What the timestamps say.
    pub const fn pairing(&self) -> &PairingMonitor {
        &self.pairing
    }

    /// Number of groups from the start in which the comparison while pulses run has
    /// shown that no camera had skipped a pulse. Groups after them still wait.
    pub fn compared_groups(&self) -> u64 {
        self.running.groups()
    }

    /// The comparison at the stop, if it has taken place.
    pub const fn audit(&self) -> Option<&AuditDecision> {
        self.audit.as_ref()
    }

    /// Whether the counts contradict what the timestamps say. That is an integrity
    /// fault of its own. It also casts doubt on segments of this run that are
    /// already published. See [`AuditDecision`] for what contradicts.
    pub fn has_contradiction(&self) -> bool {
        let audit = self.audit.as_ref();
        self.running.is_contradicted()
            || audit.is_some_and(|audit| audit.contradicts(self.pairing.fault()))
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
        let confirmed = groups.end <= pairing.confirmed().end.min(self.running.groups())
            && fault.is_none_or(|fault| fault.keeps_confirmed);
        Ok(if agreed || confirmed {
            SegmentProof::Proven
        } else {
            SegmentProof::Open
        })
    }
}
