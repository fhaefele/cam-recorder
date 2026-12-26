use std::{
    fmt,
    ops::{Deref, DerefMut},
    time::{Duration, Instant},
};

use crate::{
    AuditDecision, CameraTiming, CaptureGroups, CaptureId, Delivery, FrameRate, GroupStatus,
    Inconclusive, OtherCapture, PairingFault, PairingMonitor, PulseCountError, QuietBoundary,
    Refused, Unsettled,
    comparison::RunningComparison,
    pulses::{CountVerdict, PulseAudit},
};

/// What is known now about the pairing of a recorded segment.
///
/// The answer can change. A later contradiction may refute a segment that was
/// proven, so ask again immediately before publishing. The
/// verdict is final only for a segment that has been published.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum SegmentProof {
    /// Nothing speaks against publishing the segment as valid at this moment.
    Proven,
    /// Neither proven nor refuted. Wait for the next group, the next reading of the
    /// pulse counter or the audit at the stop. If neither comes, the segment is not valid.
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

/// One reading of the pulse counter while pulses are generated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PulseReading {
    /// The capture whose pulses were counted.
    pub capture: CaptureId,
    /// Raw pulse count of the camera that owns the generator.
    pub pulse_count: u64,
    /// A time before the counter was read.
    pub began: Instant,
    /// A time after the counter was read.
    pub ended: Instant,
}

/// The counts cannot be those of this run. They were refused and have changed nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WrongBoundary {
    OtherCapture(OtherCapture),
    /// They are not for exactly the cameras of the run, so nobody knows which camera
    /// received which number of frames.
    OtherCameras {
        counted_cameras: usize,
        cameras: usize,
    },
}

impl fmt::Display for WrongBoundary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OtherCapture(other) => other.fmt(f),
            Self::OtherCameras {
                counted_cameras,
                cameras,
            } => write!(
                f,
                "the frame counts are for {counted_cameras} cameras, not for {cameras}"
            ),
        }
    }
}

impl std::error::Error for WrongBoundary {}

impl From<OtherCapture> for WrongBoundary {
    fn from(other: OtherCapture) -> Self {
        Self::OtherCapture(other)
    }
}

impl WrongBoundary {
    fn check(boundary: &QuietBoundary, capture: CaptureId, cameras: usize) -> Result<(), Self> {
        capture.accept(boundary.capture())?;
        let counted_cameras = boundary.camera_count();
        if counted_cameras == cameras {
            Ok(())
        } else {
            Err(Self::OtherCameras {
                counted_cameras,
                cameras,
            })
        }
    }
}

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
/// # What the counts add
///
/// - *While the pulses run,* a segment is proven by the timestamps and the [comparison while
///   pulses run](#comparison-while-pulses-run) together. The timestamps alone leave a gap:
///   they [cannot show every skip](PairingMonitor#what-timestamps-cannot-show), so a wrong
///   segment could be proven, and published, before the stop. The comparison closes it.
/// - *At the stop* the counts can prove segments that are still open. They can refute any,
///   but if they only show that frames are missing, none that the comparison while pulses
///   run has covered.
/// - *If the final reading is refused or never succeeds,* the counts at the stop say
///   nothing. They prove no segment and take no proof away, so segments that the comparison
///   had not covered stay open.
///
/// # Comparison while pulses run
///
/// Timestamps alone [cannot show every skip](PairingMonitor#what-timestamps-cannot-show),
/// so the frames are also compared with the pulse counter.
///
/// A reading that finds `n` pulses shows that pulse `n`, counted from 0, had not come
/// when the reading began. It counts as soon as a later reading finds that this pulse has
/// come. The last group received ties the moment to the clock of the transfers: its
/// transfers had ended when the program had its frames. From there the earliest time of
/// any other pulse follows, because the pulses are regular.
///
/// A camera that has skipped a pulse shows a later pulse than its group from then on.
/// So if its frame of group `g` ended before a frame of pulse `g + 1` could have, the
/// camera has skipped none up to group `g`. A delay makes frames later and never
/// sooner, so it can postpone this proof but not fake it, however long it lasts.
///
/// A segment is proven while pulses run if every camera has shown this in the last
/// group of the segment or a later one, and the timestamps confirm the segment too. If
/// a frame ended before its own pulse could have caused it, or a reading finds fewer
/// pulses than groups received before it, that is a
/// [contradiction](Self::has_contradiction).
///
/// This needs the following, and nothing about delays or jitter:
///
/// - The counter counts every pulse of the generator, and a camera sends at most one
///   frame per pulse, in the order of the pulses.
/// - The time between two pulses differs from the applied period by at most 200 ppm of
///   the rate, until the generator stops.
/// - No frame ends sooner after its pulse than exposure plus readout less 0.2 ms. On the
///   hardware no frame ended more than 0.1 ms sooner.
/// - The clock of the host is off by at most a ninth between receiving a group and a
///   reading, also while it is being set. `began` is not after the reading and `received`
///   not before the program had the last frame of the group. An earlier `began` or a later
///   `received` only makes the proof weaker.
///
/// ## When a segment is proven
///
/// A reading is sharp enough if a period is longer than the sum of
///
/// - the time from exposure plus readout to the end of the transfer,
/// - the time until the program had the frames of the group before the reading,
/// - the time from the reading to the next pulse, and
/// - 0.2 ms and the tolerances of both clocks, an eighth of the time between receiving the
///   group and the reading for that of the host.
///
/// Readings at [`reading_interval`](Self::reading_interval) move from pulse to pulse, so
/// that some come just before one. One sharp reading also serves later groups. Each group
/// takes up to 200 ppm of a period from what it had to spare, so a reading with a tenth of
/// a period to spare serves 500 groups.
///
/// - **Normally a segment does not wait.** The first sharp reading comes while the
///   pairing is [settling](PairingMonitor::settling_groups), and every group is compared
///   when it is received.
/// - **A delayed camera** has to catch up first. This takes at most
///   [`longest_delay`](PairingMonitor::longest_delay) groups, for which the
///   timestamps wait as well: 4 s at 1 Hz, 80 ms at 50, 100 and 200 Hz, 23 ms at 700 Hz.
/// - **If the transfer takes most of the period,** the first proof can take many groups or
///   never come. Limit the time for which a segment may wait.
///
/// ## Missing readings
///
/// A reading that fails, comes late or is left out makes nothing wrong. It only adds
/// nothing. Without any, or if a camera has skipped a pulse that the timestamps did not
/// show, segments stay [open](SegmentProof::Open) until the stop. The counter wraps, so
/// two readings must not be further apart than 32766 periods.
///
/// ## When the generator stops
///
/// A reading after the last pulse finds no new one for another reason. It is never
/// used, because no later reading finds another pulse, whether the program has stopped
/// the generator or it has stopped by itself. The program tells its own stop with
/// [`stop_generator`](Self::stop_generator), and only the [`StoppedRun`] that this
/// returns can compare the whole run. Two readings that find the same count more than a
/// period apart end the comparison while pulses run, even if pulses come again. The groups
/// it has already shown stay proven.
///
/// ```compile_fail,E0382
/// # use cam_recorder_timing::{CameraTiming, CaptureId, FrameRate, PulseRun, QuietBoundary, StoppedRun};
/// # use std::time::Instant;
/// # fn reuse(rate: FrameRate, cameras: &[CameraTiming], mut run: StoppedRun, end: QuietBoundary) {
/// run.stop(Ok(end), Instant::now());
/// // The previous end does not know the pulses that were generated since.
/// let next = PulseRun::begin(CaptureId(2), rate, cameras, end, Instant::now());
/// # }
/// ```
pub struct PulseRun {
    capture: CaptureId,
    pairing: PairingMonitor,
    pulses: PulseAudit,
    audit: Option<AuditDecision>,
    running: RunningComparison,
    /// Before the counter was last read.
    last_read: Instant,
    /// Before the generator was told to stop.
    stopped: Option<Instant>,
    /// Groups that were passed on, also after a fault.
    received: u64,
    /// Frames of each camera in them.
    observed: Vec<u64>,
}

impl PulseRun {
    /// Call it for the start that `capture` names, directly before the pulses start.
    /// `baseline` is read after the driver was opened, because opening it generates pulses
    /// that no camera answers. `read` is a time before its later reading.
    ///
    /// # Panics
    ///
    /// If `cameras` is empty.
    pub fn begin(
        capture: CaptureId,
        rate: FrameRate,
        cameras: &[CameraTiming],
        baseline: QuietBoundary,
        read: Instant,
    ) -> Result<Self, WrongBoundary> {
        let pairing = PairingMonitor::new(rate, cameras);
        let running = RunningComparison::new(rate, cameras);
        let cameras = cameras.len();
        WrongBoundary::check(&baseline, capture, cameras)?;
        Ok(Self {
            capture,
            pairing,
            pulses: PulseAudit::begin(rate, baseline),
            audit: None,
            running,
            last_read: read,
            stopped: None,
            received: 0,
            observed: vec![0; cameras],
        })
    }

    /// Judges the next group, see [`PairingMonitor::observe`]. `received` is a time
    /// after the last of its frames was taken from the driver.
    ///
    /// Pass every group on, also the last one if some cameras never delivered a frame
    /// for it. Otherwise frames are missing at the stop that no fault explains, which
    /// refutes all groups that the comparison while pulses run has not covered.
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
        received: Instant,
    ) -> Result<ReceivedGroup, OtherCapture> {
        self.capture.accept(capture)?;
        let group = CaptureGroups::one(self.capture, self.received);
        self.received += 1;
        let status = self.pairing.observe(deliveries);
        for (observed, delivery) in self.observed.iter_mut().zip(deliveries) {
            *observed += u64::from(delivery.is_some());
        }
        // A group without a fault has a timestamp for every camera.
        let ended = deliveries.iter().map(|frame| frame.as_ref()?.timestamp_ns);
        if let (Ok(status), Some(ended_ns)) = (&status, ended.collect()) {
            self.running.observe(status.group, ended_ns, received);
        }
        Ok(ReceivedGroup { group, status })
    }

    /// Compares a reading of the pulse counter with the frames. Pass the readings in
    /// the order in which they were taken. It does not matter whether groups that
    /// were received later have already been observed.
    ///
    /// Readings that began after the program told the generator to stop only follow the
    /// counter and are not compared.
    ///
    /// Returns the pulses since the baseline. After an error no later reading counts,
    /// and the comparison at the stop can only be inconclusive.
    pub fn read_pulses(&mut self, reading: PulseReading) -> Result<u64, Refused<PulseCountError>> {
        self.capture.accept(reading.capture)?;
        let elapsed = reading.ended.saturating_duration_since(self.last_read);
        self.last_read = reading.began;
        let pulses = self.pulses.sample(reading.pulse_count, elapsed);
        let pulses = pulses.map_err(Refused::Failed)?;
        if self.stopped.is_none_or(|stopped| reading.began < stopped) {
            self.running.read(pulses, reading.began, reading.ended);
        }
        Ok(pulses)
    }

    /// How long to wait between the beginnings of two readings.
    ///
    /// 0.618 periods, and above 309 Hz one or more periods longer so that it is at least
    /// 2 ms: 618 ms at 1 Hz, 6.2 ms at 100 Hz, 3.1 ms at 200 Hz and 2.3 ms at 700 Hz. A
    /// loop that takes a little longer each time does no harm.
    pub fn reading_interval(rate: FrameRate) -> Duration {
        RunningComparison::reading_interval(rate)
    }

    /// Stops the generator with `command`, whose result it returns too. `began` is a time
    /// before the command: pass `Instant::now()` here.
    ///
    /// Frames and readings from before the command may still arrive. Pass them to the
    /// [`StoppedRun`].
    pub fn stop_generator<T>(
        mut self,
        began: Instant,
        command: impl FnOnce() -> T,
    ) -> (StoppedRun, T) {
        self.stopped = Some(began);
        (StoppedRun(self), command())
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

    /// Whether the counts at the stop contradict what the frames say. That is an
    /// integrity fault of its own. Then [`judge`](Self::judge) also the segments of this
    /// run again that are already published.
    ///
    /// The readings of the counter allow certain numbers of pulses, and the frames of each
    /// camera a range. It is a contradiction if no number fits all of them.
    ///
    /// - **Counter.** Without an error it is one number. If the counter may have [wrapped
    ///   unnoticed](PulseCountError::AmbiguousGap) or a reading could not be true, it is
    ///   every number with which the counter shows the final value, but none below the
    ///   pulses that were already counted. If the final value or the one of the baseline
    ///   does not fit the counter, it is any number from these pulses on.
    /// - **Camera.** It is the frames received between the baseline and the stop and as many
    ///   more as the fault states in [`missing`](PairingFault::missing), and without a
    ///   range there or without a fault none. If a fault has taken the proof of confirmed
    ///   groups away, no frame may be missing, because the skip may have come before them.
    ///   If fewer frames were received than the run has observed, there is no such number.
    ///
    /// Without an accepted reading at the stop there is nothing to compare.
    ///
    /// Frames that are missing after a fault are no contradiction if the
    /// [comparison while pulses run](Self#comparison-while-pulses-run) covers all groups
    /// that are confirmed. They were missed later, where nothing is proven anyway.
    pub fn has_contradiction(&self) -> bool {
        let confirmed_end = self.pairing.confirmed().end;
        self.running.is_contradicted()
            || match self.count_verdict() {
                CountVerdict::Possible => false,
                CountVerdict::MoreMissing => {
                    self.pairing.fault().is_none() || self.running.groups() < confirmed_end
                }
                CountVerdict::Impossible => true,
            }
    }

    fn count_verdict(&self) -> CountVerdict {
        let fault = self.pairing.fault();
        let lost_proof = fault.is_some_and(|fault| !fault.keeps_confirmed);
        let must_agree = lost_proof && !self.pairing.confirmed().is_empty();
        self.pulses
            .compare_frames(&self.observed, fault, must_agree)
    }

    /// Decides about the segment with these groups of this run.
    ///
    /// - A fault inside the segment or before it refutes it.
    /// - A [contradiction](Self::has_contradiction) between counts and timestamps
    ///   refutes it, even if its groups are confirmed. If the only contradiction is that
    ///   more frames are missing than the timestamps explain, it does not concern a
    ///   segment that the comparison while pulses run covers, because no camera had
    ///   skipped a pulse until then.
    /// - A comparison at the stop that agrees about the whole run proves all other groups.
    ///   Without a fault it must not count more frames than this run was given, because
    ///   the program has then lost a group, and nobody knows which one.
    /// - Confirmed groups are proven if the [comparison while pulses
    ///   run](Self#comparison-while-pulses-run) covers them, unless a later fault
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
        let is_compared = groups.end <= self.running.groups();
        let is_refuted = match self.count_verdict() {
            CountVerdict::Possible => false,
            CountVerdict::MoreMissing => !is_compared,
            CountVerdict::Impossible => true,
        };
        if is_refuted || self.running.is_contradicted() {
            return Ok(SegmentProof::Refuted);
        }
        // The monitor stops counting at a fault, but pulses and frames go on.
        let agreed = self.audit.as_ref().is_some_and(|audit| {
            matches!(*audit, AuditDecision::Agreed { pulses }
                if pulses == pairing.received_groups()
                    || fault.is_some() && pulses > pairing.received_groups())
        });
        let confirmed = is_compared
            && groups.end <= pairing.confirmed().end
            && fault.is_none_or(|fault| fault.keeps_confirmed);
        Ok(if agreed || confirmed {
            SegmentProof::Proven
        } else {
            SegmentProof::Open
        })
    }
}

/// A [`PulseRun`] whose generator was told to stop.
///
/// It still takes the last groups and readings, and it alone can compare the pulses and
/// frames of the whole run.
pub struct StoppedRun(PulseRun);

impl StoppedRun {
    /// Compares pulses and frames at the stop. `read` is a time after the end
    /// boundary was read.
    ///
    /// The first boundary decides and a second one changes nothing. If
    /// [`QuietBoundary::settled`] fails, read again and repeat it until the program
    /// gives up, and only then pass its error on. A boundary that is reached after all
    /// still decides. One that is refused does not.
    pub fn stop(
        &mut self,
        end: Result<QuietBoundary, Unsettled>,
        read: Instant,
    ) -> Result<&AuditDecision, WrongBoundary> {
        match &end {
            Ok(end) => WrongBoundary::check(end, self.0.capture, self.0.observed.len())?,
            Err(unsettled) => unsettled.accepted_by(self.0.capture)?,
        }
        let elapsed = read.saturating_duration_since(self.0.last_read);
        let decided = self.0.audit.take().filter(|audit| {
            !matches!(
                audit,
                AuditDecision::Inconclusive(Inconclusive::Unsettled(_))
            )
        });
        let audit = decided.unwrap_or_else(|| self.0.pulses.finish(end, elapsed));
        Ok(self.0.audit.insert(audit))
    }
}

impl Deref for StoppedRun {
    type Target = PulseRun;

    fn deref(&self) -> &PulseRun {
        &self.0
    }
}

impl DerefMut for StoppedRun {
    fn deref_mut(&mut self) -> &mut PulseRun {
        &mut self.0
    }
}
