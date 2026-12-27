use std::{
    fmt,
    ops::{Deref, DerefMut},
    time::Duration,
};

use cam_recorder_events::HostNanos;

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
    pub began: HostNanos,
    /// A time after the counter was read.
    pub ended: HostNanos,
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
/// # When a segment is valid
///
/// 1. The timestamps find faults. A fault ends the run for its first doubtful group and all
///    later ones.
/// 2. A segment is proven if the [comparison while pulses
///    run](#comparison-while-pulses-run) covers it and the timestamps confirm it. This
///    cannot be lost through a later fault, and no count at the stop is needed for it.
/// 3. At a stop without any fault, complete counts that agree prove all other segments.
/// 4. After a fault, or if frames are missing at the stop, all other segments are refuted.
/// 5. Counts that [cannot be true](Self::has_contradiction) refute every segment.
///
/// Until then a segment is open. The timestamps alone prove nothing, because they
/// [cannot show every skip](PairingMonitor#what-timestamps-cannot-show). Without an accepted
/// reading at the stop, segments that are still open stay open and must not be published as
/// valid.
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
/// The comparison covers a segment if every camera has shown this in the last group of the
/// segment or a later one. If a frame ended before its own pulse could have caused it, or
/// a reading finds fewer pulses than groups received before it, that is a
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
///   never come. [`longest_wait`](Self::longest_wait) says when to give up.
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
/// # use cam_recorder_events::HostNanos;
/// # fn reuse(rate: FrameRate, cameras: &[CameraTiming], mut run: StoppedRun, end: QuietBoundary, now: HostNanos) {
/// run.stop(Ok(end), now);
/// // The previous end does not know the pulses that were generated since.
/// let next = PulseRun::begin(CaptureId(2), rate, cameras, end, now);
/// # }
/// ```
pub struct PulseRun {
    capture: CaptureId,
    pairing: PairingMonitor,
    pulses: PulseAudit,
    audit: Option<AuditDecision>,
    running: RunningComparison,
    /// Before the generator was told to stop.
    stopped: Option<HostNanos>,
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
        read: HostNanos,
    ) -> Result<Self, WrongBoundary> {
        WrongBoundary::check(&baseline, capture, cameras.len())?;
        Ok(Self {
            capture,
            pairing: PairingMonitor::new(rate, cameras),
            pulses: PulseAudit::begin(rate, baseline, read),
            audit: None,
            running: RunningComparison::new(rate, cameras),
            stopped: None,
            received: 0,
            observed: vec![0; cameras.len()],
        })
    }

    /// Judges the next group, see [`PairingMonitor::observe`]. `received` is a time
    /// after the last of its frames was taken from the driver.
    ///
    /// Pass every group on, also the last one if some cameras never delivered a frame
    /// for it. Otherwise frames are missing at the stop, which refutes all groups that the
    /// comparison while pulses run has not covered.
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
        received: HostNanos,
    ) -> Result<ReceivedGroup, OtherCapture> {
        self.capture.accept(capture)?;
        let group = CaptureGroups::one(self.capture, self.received);
        self.received += 1;
        let is_first_fault = self.pairing.fault().is_none();
        let mut status = self.pairing.observe(deliveries);
        if let Err(fault) = &mut status {
            if is_first_fault {
                self.pairing.trust_only(self.running.frames());
            }
            if let Some(trusted) = self.pairing.fault() {
                fault.clone_from(trusted);
            }
        }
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
    /// Returns the pulses since the baseline. A value that cannot be true is an error and
    /// proves nothing, and the next one that can is compared again. If the counter may have
    /// wrapped unnoticed since the last such value, which is possible after more than 32766
    /// periods, no later reading counts and the comparison at the stop can only be
    /// inconclusive.
    pub fn read_pulses(&mut self, reading: PulseReading) -> Result<u64, Refused<PulseCountError>> {
        self.capture.accept(reading.capture)?;
        let PulseReading {
            pulse_count,
            began,
            ended,
            ..
        } = reading;
        let pulses = self.pulses.sample(pulse_count, began, ended);
        let pulses = pulses.map_err(Refused::Failed)?;
        if self.stopped.is_none_or(|stopped| began < stopped) {
            self.running.read(pulses, began, ended);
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

    /// How long a segment may stay [open](SegmentProof::Open) after its last group was
    /// received, before it is not worth waiting any longer.
    ///
    /// These are twice as many periods as there are
    /// [settling groups](PairingMonitor::settling_groups): 10 s at 1 Hz, 200 ms at 50 Hz,
    /// 170 ms at 200 Hz and 49 ms at 700 Hz. The first half is for a delayed camera to
    /// catch up. In the second half at least eight readings at
    /// [`reading_interval`](Self::reading_interval) are taken at up to 700 Hz, and one of
    /// them comes less than 0.15 periods before a pulse. If that is [sharp
    /// enough](Self#when-a-segment-is-proven), the segment is proven by then. A proof can
    /// come later too, but nothing promises it.
    pub fn longest_wait(rate: FrameRate) -> Duration {
        let periods = 2 * PairingMonitor::settling_groups(rate);
        Duration::from_secs_f64(periods as f64 / rate.hz())
    }

    /// Stops the generator with `command`, whose result it returns too. `began` is a time
    /// before the command, so read the clock directly before this call.
    ///
    /// Frames and readings from before the command may still arrive. Pass them to the
    /// [`StoppedRun`].
    pub fn stop_generator<T>(
        mut self,
        began: HostNanos,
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

    /// Whether pulses and frames contradict each other. That is an integrity fault of its
    /// own, which has to be reported. [`judge`](Self::judge) then also the segments of this
    /// run again that are already published.
    ///
    /// These cannot be true, so they refute every segment:
    ///
    /// - More frames of a camera than pulses, or fewer than the run has observed.
    /// - A frame that ended before its pulse can have caused it, or a reading while pulses
    ///   run that finds fewer pulses than groups.
    ///
    /// Without a fault, frames that are missing at the stop are a contradiction too, because
    /// the timestamps have not shown a skip. It concerns only segments that the [comparison
    /// while pulses run](Self#comparison-while-pulses-run) does not cover: no camera had
    /// skipped a pulse until then. After a fault nobody expects the counts to agree, however
    /// many more frames are lost until the pulses stop.
    ///
    /// If the pulses are not known exactly, there were at least as many as the readings
    /// have counted, and at least as many as the camera with the most frames has received.
    pub fn has_contradiction(&self) -> bool {
        match self.compare_counts() {
            CountVerdict::Impossible => true,
            CountVerdict::FramesMissing => self.pairing.fault().is_none(),
            CountVerdict::Possible => false,
        }
    }

    /// All counts together, those while the pulses run and those at the stop.
    fn compare_counts(&self) -> CountVerdict {
        if self.running.is_contradicted() {
            return CountVerdict::Impossible;
        }
        self.pulses.compare_frames(&self.observed)
    }

    /// Decides about the segment with these groups of this run, see [when a segment is
    /// valid](Self#when-a-segment-is-valid).
    pub fn judge(&self, segment: &CaptureGroups) -> Result<SegmentProof, InvalidSegment> {
        let own = self.capture.accept(segment.capture());
        own.map_err(InvalidSegment::OtherCapture)?;
        let groups = segment.numbers();
        let confirmed = self.pairing.confirmed();
        if groups.is_empty() {
            return Err(InvalidSegment::Empty);
        }
        if groups.start < confirmed.start {
            return Err(InvalidSegment::Settling);
        }
        let counts = self.compare_counts();
        let is_compared = groups.end <= confirmed.end.min(self.running.groups());
        // If more pulses than groups were counted, the program has lost a group, and nobody
        // knows which one.
        let agreed = matches!(self.audit, Some(AuditDecision::Agreed { pulses })
            if pulses == self.pairing.received_groups());
        Ok(if counts == CountVerdict::Impossible {
            SegmentProof::Refuted
        } else if is_compared {
            SegmentProof::Proven
        } else if self.pairing.fault().is_some() || counts == CountVerdict::FramesMissing {
            SegmentProof::Refuted
        } else if agreed {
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
        read: HostNanos,
    ) -> Result<&AuditDecision, WrongBoundary> {
        match &end {
            Ok(end) => WrongBoundary::check(end, self.0.capture, self.0.observed.len())?,
            Err(unsettled) => unsettled.accepted_by(self.0.capture)?,
        }
        let decided = self.0.audit.take().filter(|audit| {
            !matches!(
                audit,
                AuditDecision::Inconclusive(Inconclusive::Unsettled(_))
            )
        });
        let audit = decided.unwrap_or_else(|| self.0.pulses.finish(end, read));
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
