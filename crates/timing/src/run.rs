use std::{
    fmt,
    ops::{Deref, DerefMut, Range},
    time::Duration,
};

use cam_recorder_events::HostNanos;

use crate::{
    AuditDecision, CameraTiming, CaptureGroups, CaptureId, Contradiction, Delivery, FrameRate,
    GroupStatus, Inconclusive, OtherCapture, PairingFault, PulseCountError, QuietBoundary, Refused,
    Unsettled, comparison::RunningComparison, pairing::PairingMonitor, pulses::PulseAudit,
};

/// What is known now about the pairing of a recorded segment.
///
/// The answer can change. A later [contradiction](PulseRun::contradiction) may refute a
/// segment that was proven, so ask again immediately before publishing, and after a
/// contradiction also for the segments that are already published.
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
        Self::check_cameras(boundary.camera_count(), cameras)
    }

    const fn check_cameras(counted_cameras: usize, cameras: usize) -> Result<(), Self> {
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
///
/// A fault or a contradiction is lost if nobody looks at it, so there is no way to take only
/// one part.
///
/// ```compile_fail,E0616
/// # use cam_recorder_timing::{CaptureGroups, ReceivedGroup};
/// # fn name(received: ReceivedGroup) -> CaptureGroups {
/// received.group
/// # }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub struct ReceivedGroup {
    group: CaptureGroups,
    status: Result<GroupStatus, PairingFault>,
    contradiction: Option<Contradiction>,
}

impl ReceivedGroup {
    /// The name of the group for [judging](PulseRun::judge) a segment with it, what the
    /// timestamps show, and a contradiction if this group is the first to show it.
    ///
    /// Look at the contradiction before you leave because of a fault. One group can show both,
    /// and later calls do not return it again. [`PulseRun::contradiction`] keeps it.
    #[must_use = "a contradiction is only returned once"]
    pub fn into_parts(
        self,
    ) -> (
        CaptureGroups,
        Result<GroupStatus, PairingFault>,
        Option<Contradiction>,
    ) {
        (self.group, self.status, self.contradiction)
    }
}

/// A pulse count that a [`PulseRun`] has taken. Like [`ReceivedGroup`], it only comes apart as
/// a whole.
///
/// ```compile_fail,E0616
/// # use cam_recorder_timing::{PulseReading, PulseRun};
/// # fn count(run: &mut PulseRun, reading: PulseReading) -> u64 {
/// run.read_pulses(reading).unwrap().pulses
/// # }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub struct CountedPulses {
    pulses: u64,
    contradiction: Option<Contradiction>,
}

impl CountedPulses {
    /// The pulses since the baseline, and a contradiction if this reading is the first to
    /// show it.
    #[must_use = "a contradiction is only returned once"]
    pub fn into_parts(self) -> (u64, Option<Contradiction>) {
        (self.pulses, self.contradiction)
    }
}

/// What the comparison at the stop says. Like [`ReceivedGroup`], it only comes apart as a
/// whole.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub struct RunEnd {
    audit: AuditDecision,
    contradiction: Option<Contradiction>,
}

impl RunEnd {
    /// The result, which never says that the counts agree if there is any contradiction, and a
    /// contradiction if these counts are the first to show it.
    #[must_use = "a contradiction is only returned once"]
    pub fn into_parts(self) -> (AuditDecision, Option<Contradiction>) {
        (self.audit, self.contradiction)
    }
}

/// Everything that is known about the frames between one start of the pulses and
/// their stop.
///
/// It is the only place that decides whether the pairing of a recorded segment may be
/// called valid. Begin a new run for every start.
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
///    cannot be lost through a later fault, and no count at the stop is needed for it. The
///    last group that can add to it is the one that shows the fault.
/// 3. At a stop without any fault, complete counts that agree prove all other segments.
/// 4. After a fault, or if frames are missing at the stop, all other segments are refuted.
/// 5. Counts that [cannot be true](Self::contradiction) refute every segment.
///
/// Until then a segment is open. Without an accepted reading at the stop, segments that are
/// still open stay open and must not be published as valid.
///
/// # What the timestamps show
///
/// Every transfer is compared with the time expected from the pulses, exposure and readout.
/// A camera that skips a pulse is behind by a whole period from then on, which is a fault.
/// It is found one group later if the camera is otherwise regular. Not a fault are
///
/// - jitter within [`jitter_bound_ns`](Self::jitter_bound_ns), 2.432 ms at 200 Hz, and
/// - a delay of at most [`longest_delay`](Self::longest_delay) groups, if every late frame
///   comes closer to its pulse by at least a twentieth of a period.
///
/// The first [settling groups](Self::settling_groups) only establish the expected time and
/// cannot be part of a segment.
///
/// The timestamps alone prove nothing. They cannot show, for example, a pulse that all
/// cameras skip while settling, or a skip next to a camera that is late from the start for
/// longer than the tolerated delay.
///
/// # Comparison while pulses run
///
/// A reading that finds `n` pulses shows that the counter had not shown pulse `n`, counted
/// from 0, when the reading began. It counts as soon as a later reading finds that this pulse
/// has come. The last group received ties the moment to the clock of the transfers: its
/// transfers had ended when the program had its frames. From there the earliest time at which
/// the counter can have shown any other pulse follows, because the pulses are regular. The
/// counter does not show all of them equally soon, which costs 10 us.
///
/// A camera that has skipped a pulse shows a later pulse than its group from then on.
/// So if its frame of group `g` ended before a frame of pulse `g + 1` could have, the
/// camera has skipped none up to group `g`. A delay makes frames later and never
/// sooner, so it can postpone this proof but not fake it, however long it lasts.
///
/// The comparison covers a segment if every camera has shown this in the last group of the
/// segment or a later one. Lost or repeated deliveries and missing timestamps do not disturb
/// it: a frame says nothing if its camera may have sent an earlier pulse than that of its
/// group, or if its time is missing or cannot be true. If a frame ended before its own pulse
/// could have caused it, or a reading does not count a pulse whose frames had ended long
/// enough before, that is a [contradiction](Self::contradiction). A reading is compared with
/// all groups since the reading before it that was confirmed, and with the groups that are
/// passed on after it.
///
/// This needs the following, and nothing about delays or jitter:
///
/// - The counter counts every pulse of the generator, and a camera sends at most one
///   frame per pulse, in the order of the pulses.
/// - The counter counts the *start* of a pulse. With one that counts the end, a wide pulse
///   could give a wrong proof. Measured with the applet Acq_QuadCXP12Area 2.4.8.0 and widths
///   up to 150 ms.
/// - The counter shows one pulse at most 10 us later after its start than another one. On the
///   hardware two pulses differed by about 5 us, and by less than 8 us including the
///   uncertainty of the reading. The first one was shown about 0.1 ms late, so nothing follows
///   from the time at which it is shown or at which its frames end, except that the next one is
///   due less than two periods later.
/// - Every reading that can be true is true. One that is too low, such as a repeated old
///   value, could give a wrong proof. One that is too high could do so only after the
///   generator has stopped by itself, and directly before the stop it makes frames seem to
///   be missing. Readings cannot all be true if the count rises by more or by fewer pulses
///   than the rate allows between any two of them. The limits are exact, with one pulse of
///   room because nobody knows how close to a pulse a reading was. One that finds too many is
///   an error. One that finds too few shows that the generator has stopped.
/// - All cameras share one transfer clock. A timestamp is true, or it is missing or not later
///   than the one before. A wrong one that is later is not recognised. It could give a wrong
///   proof if a camera has also skipped a pulse and the timestamps do not show that.
/// - The time between two pulses differs from the applied period by at most 200 ppm of
///   the rate, until the generator stops.
/// - No frame ends sooner after the counter shows its pulse than exposure plus readout less
///   0.2 ms, except for the first pulse. On the hardware no frame ended more than 0.1 ms
///   sooner.
/// - Of these two limits only the sum decides: the difference between two pulses and the time by
///   which a frame ends sooner must stay below 0.21 ms together. Measure both again for another
///   applet or board.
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
/// - 0.21 ms and the tolerances of both clocks, an eighth of the time between receiving the
///   group and the reading for that of the host.
///
/// Two things decide whether that ever happens, and both are up to the caller:
///
/// - **Read every [`reading_interval`](Self::reading_interval), not once per group.** Such
///   readings move from pulse to pulse, so that some come just before one. Readings right
///   after every group always come at the same time after a pulse. With some exposures that
///   is never sharp, and nothing is proven before the stop.
/// - **Pass the time when the driver gave the frame as `received`,** not the time after its
///   image was copied or when a message about it arrived. At 200 Hz nothing is proven
///   before the stop if it is always 5 ms after the end of the transfer.
///
/// One sharp reading also serves later groups. Each group takes up to 200 ppm of a period
/// from what it had to spare, so a reading with a tenth of a period to spare serves 500
/// groups.
///
/// - **Normally a segment does not wait.** The first sharp reading comes while the
///   pairing is [settling](Self::settling_groups), and every group is compared when it is
///   received.
/// - **A delayed camera** has to catch up first. This takes at most
///   [`longest_delay`](Self::longest_delay) groups, for which the timestamps wait as
///   well: 4 s at 1 Hz, 80 ms at 50, 100 and 200 Hz, 23 ms at 700 Hz.
/// - **If the transfer or the way to the program takes most of the period,** the first proof
///   can take many groups or never come. [`longest_wait`](Self::longest_wait) says when to
///   give up.
///
/// ## Missing readings
///
/// A reading that fails, comes late or is left out makes nothing wrong. It only adds
/// nothing. Without any, or if a camera has skipped a pulse that the timestamps did not
/// show, segments stay [open](SegmentProof::Open) until the stop. A reading also adds nothing if
/// more than 1024 groups come after it before the next one finds more pulses. The counter wraps, so
/// two readings must not be further apart than 32766 periods. If they are, or if two in a row
/// cannot be true, the [counter is lost](Self::is_counter_lost) and nothing more is proven.
///
/// ## When the generator stops
///
/// A reading after the last pulse finds no new one for another reason. It is never
/// used, because no later reading finds another pulse, whether the program has stopped
/// the generator or it has stopped by itself. The program tells its own stop with
/// [`stop_generator`](Self::stop_generator), and only the [`StoppedRun`] that this
/// returns can compare the whole run. If the count rises by fewer pulses than the lowest
/// rate gives, or not at all for more than a period, the generator has stopped or paused. Then
/// no later reading proves anything, even if pulses come again. What was read before still
/// holds, and the groups it has shown stay proven.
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
    contradiction: Option<Contradiction>,
    running: RunningComparison,
    /// Groups from the first one that were proven when the counter was lost.
    proven_at_loss: Option<u64>,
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
            contradiction: None,
            running: RunningComparison::new(rate, cameras),
            proven_at_loss: None,
            stopped: None,
            received: 0,
            observed: vec![0; cameras.len()],
        })
    }

    /// Judges the next group. `deliveries` holds one entry per camera, `None` where no frame
    /// was received before the [capture deadline](crate::capture_deadline). `received` is the
    /// time directly after the driver gave the last of these frames.
    ///
    /// Pass every group on, also the last one if some cameras never delivered a frame
    /// for it. Otherwise frames are missing at the stop, which refutes all groups that the
    /// comparison while pulses run has not covered.
    ///
    /// The group is counted and named even if it shows a fault. After a fault the same one
    /// is returned for every further group. Such groups prove nothing more, but their frames can
    /// still show a contradiction.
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
        let number = self.received;
        let group = CaptureGroups::one(self.capture, number);
        self.received += 1;
        let is_first_fault = self.pairing.fault().is_none();
        let mut status = self.pairing.observe(deliveries);
        // Before a fault ends all proofs, its own frames may still show what is right.
        self.running.observe(number, deliveries, received);
        if let Err(fault) = &mut status {
            if is_first_fault {
                self.pairing.trust_only(self.running.frames());
                self.running.stop_proving();
            }
            if let Some(trusted) = self.pairing.fault() {
                fault.clone_from(trusted);
            }
        }
        for (observed, delivery) in self.observed.iter_mut().zip(deliveries) {
            *observed += u64::from(delivery.is_some());
        }
        Ok(ReceivedGroup {
            group,
            status,
            contradiction: self.new_contradiction(),
        })
    }

    /// Compares a reading of the pulse counter with the frames. Pass the readings in
    /// the order in which they were taken, and each one before the groups that were received
    /// after it. If such a group has shown a fault before the reading is passed on, the reading
    /// proves nothing any more, and segments that it would have proven are refuted.
    ///
    /// Readings that began after the program told the generator to stop only follow the
    /// counter and are not compared. Readings after a fault prove nothing more, but can still
    /// show a contradiction. Pass all readings on before [`StoppedRun::stop`]: after its
    /// counts an older value cannot be true.
    ///
    /// A value that cannot be true is an error and proves nothing, and the next one that can
    /// is compared again. After two such values in a row the counter may have started again,
    /// and more than 32766 periods (163 s at 200 Hz) after the last good value it may have
    /// wrapped unnoticed. Then the [counter is lost](Self::is_counter_lost): every later reading
    /// is an error, and nothing more is proven. The same follows if more than 1024 readings with
    /// different counts wait for groups that were not passed on. With steady pulses and
    /// readings every [`reading_interval`](Self::reading_interval), this takes about
    /// 5.1 s at 200 Hz or 2.4 s at 700 Hz. Repeated counts take no extra space.
    pub fn read_pulses(
        &mut self,
        reading: PulseReading,
    ) -> Result<CountedPulses, Refused<PulseCountError>> {
        self.capture.accept(reading.capture)?;
        let PulseReading {
            pulse_count,
            began,
            ended,
            ..
        } = reading;
        let pulses = self.pulses.sample(pulse_count, began, ended);
        self.end_proofs_if_lost();
        let pulses = pulses.map_err(Refused::Failed)?;
        if self.stopped.is_none_or(|stopped| began < stopped)
            && let Err(error) = self.running.read(pulses, began, ended)
        {
            self.pulses.lose_counter(error);
            self.end_proofs_if_lost();
            return Err(Refused::Failed(error));
        }
        Ok(CountedPulses {
            pulses,
            contradiction: self.new_contradiction(),
        })
    }

    /// Whether the number of pulses can no longer be told, whatever is read later. Then
    /// [`read_pulses`](Self::read_pulses) only returns errors, and the comparison at the stop
    /// can only be inconclusive. Only a new run counts again.
    ///
    /// That is so
    ///
    /// - after two values in a row that cannot be true, because the counter may have started
    ///   again,
    /// - after more than 32766 periods without a value that can be true, because it may have
    ///   wrapped unnoticed, as soon as it is read again, whatever it shows,
    /// - if the groups are more than 1024 readings with different counts behind, because no
    ///   more are kept to be compared with them, and
    /// - from the start if the value of the baseline does not fit the counter.
    ///
    /// A single value that cannot be true is only left out. A count that rises too slowly or not
    /// at all is no loss either: it shows that the generator has stopped, which ends the
    /// comparison while pulses run, but the count is right as far as anybody can tell.
    ///
    /// From then on no segment is proven that is not proven yet, neither by earlier readings nor
    /// by the counts at the stop. The generator may have started again together with the counter,
    /// and then its pulses do not follow those that were counted. The loss itself leaves earlier
    /// proofs intact. A group passed on late can still contradict the readings before the loss
    /// and refute those proofs.
    pub const fn is_counter_lost(&self) -> bool {
        self.pulses.is_counter_lost()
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
    /// [settling groups](Self::settling_groups): 10 s at 1 Hz, 200 ms at 50 Hz,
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

    /// The first fault that the timestamps show.
    pub const fn fault(&self) -> Option<&PairingFault> {
        self.pairing.fault()
    }

    /// The groups whose frames belong to one pulse each as far as the timestamps can tell.
    /// The range starts after the [settling groups](Self::settling_groups) and is empty until
    /// one is confirmed. No group ever leaves it.
    ///
    /// This is no proof. Only [`judge`](Self::judge) says whether a segment is valid.
    pub const fn confirmed(&self) -> Range<u64> {
        self.pairing.confirmed()
    }

    /// Largest number of groups in a row in which a camera may be late.
    ///
    /// These are the periods in 80 ms, rounded up, but at least 4 and at most 16. Above
    /// 200 Hz the tolerated time is therefore shorter than 80 ms.
    pub const fn longest_delay(rate: FrameRate) -> u64 {
        PairingMonitor::longest_delay(rate)
    }

    /// Number of groups after a start that only establish the expected time. Recording can
    /// begin with the group after them.
    pub const fn settling_groups(rate: FrameRate) -> u64 {
        PairingMonitor::settling_groups(rate)
    }

    /// Spread of the transfer times of regular frames, from the earliest to the latest
    /// deviation, below which no jitter is reported.
    pub const fn jitter_bound_ns(rate: FrameRate) -> i64 {
        PairingMonitor::jitter_bound_ns(rate)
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

    /// How pulses and frames contradict each other, if they do. That is an integrity fault
    /// of its own, which has to be reported. [`judge`](Self::judge) then also the segments of
    /// this run again that are already published.
    ///
    /// [`observe`](Self::observe), [`read_pulses`](Self::read_pulses) and
    /// [`stop`](StoppedRun::stop) return it once, when they find it. The first one stays,
    /// unless frames were [missing](Contradiction::FramesMissing) and something else is found
    /// that refutes the compared segments too.
    ///
    /// After a fault nobody expects the counts to agree, so frames that are missing at the
    /// stop are no contradiction then, however many more are lost until the pulses stop.
    ///
    /// If the pulses are not known exactly, there were at least as many as the readings
    /// have counted, and at least as many as the camera with the most frames has received.
    pub const fn contradiction(&self) -> Option<&Contradiction> {
        self.contradiction.as_ref()
    }

    /// Number of groups from the start that are proven without any count at the stop.
    fn proven_groups(&self) -> u64 {
        let now = || self.pairing.confirmed().end.min(self.running.groups());
        self.proven_at_loss.unwrap_or_else(now)
    }

    fn end_proofs_if_lost(&mut self) {
        if self.is_counter_lost() && self.proven_at_loss.is_none() {
            self.proven_at_loss = Some(self.proven_groups());
            self.running.end();
        }
    }

    fn new_contradiction(&mut self) -> Option<Contradiction> {
        let refutes_every_segment = |known: &Contradiction| known.refutes_every_segment();
        if self
            .contradiction
            .as_ref()
            .is_some_and(refutes_every_segment)
        {
            return None;
        }
        let running = self.running.contradiction().cloned();
        let found = running.or_else(|| self.pulses.contradiction(&self.observed))?;
        let is_explained = self.contradiction.is_some() || self.pairing.fault().is_some();
        if is_explained && !found.refutes_every_segment() {
            return None;
        }
        self.contradiction = Some(found.clone());
        self.audit = self.audit.take().map(|audit| self.corrected(audit));
        Some(found)
    }

    /// Counts that agree with each other prove nothing if anything contradicts them.
    fn corrected(&self, audit: AuditDecision) -> AuditDecision {
        match (&audit, &self.contradiction) {
            (AuditDecision::Agreed { .. }, Some(contradiction)) => {
                AuditDecision::Contradicted(contradiction.clone())
            }
            _ => audit,
        }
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
        let is_compared = groups.end <= self.proven_groups();
        // If more pulses than groups were counted, the program has lost a group, and nobody
        // knows which one.
        let agreed = matches!(self.audit, Some(AuditDecision::Agreed { pulses })
            if pulses == self.received);
        let contradiction = self.contradiction.as_ref();
        Ok(
            if contradiction.is_some_and(Contradiction::refutes_every_segment) {
                SegmentProof::Refuted
            } else if is_compared {
                SegmentProof::Proven
            } else if self.pairing.fault().is_some() || contradiction.is_some() {
                SegmentProof::Refuted
            } else if agreed {
                SegmentProof::Proven
            } else {
                SegmentProof::Open
            },
        )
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
    /// Pass all groups and all readings of the pulse counter on before. A group that comes
    /// later still counts, but until then its frames seem to be missing. So segments can be
    /// refuted that it proves afterwards, and [`FramesMissing`](Contradiction::FramesMissing)
    /// can be reported although it shows the fault that explains them.
    ///
    /// The first boundary decides and a second one changes nothing. If
    /// [`QuietBoundary::settled`] fails, read again and repeat it until the program
    /// gives up, and only then pass its error on. A boundary that is reached after all
    /// still decides. One that is refused does not.
    pub fn stop(
        &mut self,
        end: Result<QuietBoundary, Unsettled>,
        read: HostNanos,
    ) -> Result<RunEnd, WrongBoundary> {
        let cameras = self.0.observed.len();
        match &end {
            Ok(end) => WrongBoundary::check(end, self.0.capture, cameras)?,
            Err(unsettled) => {
                unsettled.accepted_by(self.0.capture)?;
                WrongBoundary::check_cameras(unsettled.cameras_unlike(cameras), cameras)?;
            }
        }
        let decided = self.0.audit.take().filter(|audit| {
            !matches!(
                audit,
                AuditDecision::Inconclusive(Inconclusive::Unsettled(_))
            )
        });
        let audit = decided.unwrap_or_else(|| self.0.pulses.finish(end, read));
        self.0.end_proofs_if_lost();
        let contradiction = self.0.new_contradiction();
        let audit = self.0.corrected(audit);
        self.0.audit = Some(audit.clone());
        Ok(RunEnd {
            audit,
            contradiction,
        })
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
