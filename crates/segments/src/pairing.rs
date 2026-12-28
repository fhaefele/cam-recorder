//! The only place that asks `cam-recorder-timing` about the pairing of frames.

use crate::{
    AcquisitionStart, EndRefused, Group, NoFinalCounts, Received, StartRefused,
    group::{Facts, InvalidGroup, LastFrame},
};
use cam_recorder_events::{
    CorrespondenceFault, DeviceNanos, ErrorType, Fault, FaultEvidence, HostNanos,
};
use cam_recorder_timing::{
    CaptureGroups, CaptureId, Contradiction, Delivery, FrameEvidence, GroupEvidence, OtherCapture,
    PairingFault, PairingFaultCause, PulseCountError, PulseReading, PulseRun, QuietBoundary,
    Refused, SegmentProof, StoppedRun,
};
use std::{ops::Range, time::Duration};

/// How long a segment waits at most for readings of the pulse counter that do not come.
const LONGEST_PAUSE: Duration = Duration::from_secs(5);

/// What is known about the pairing of one acquisition.
pub(crate) struct Pairing {
    capture: CaptureId,
    /// Only empty while the generator is being stopped.
    run: Option<Run>,
    longest_wait: Duration,
    period_ns: i64,
    /// The latest known time of each camera.
    last_times: Vec<Option<DeviceNanos>>,
    /// A time was not later than the one before. All cameras share one clock, so none of its
    /// times proves or refutes anything from then on.
    is_clock_wrong: bool,
    /// When the program had the newest frame, or later than that.
    last_received: HostNanos,
    /// When the newest good reading of the pulse counter began.
    last_reading: HostNanos,
    /// The end of the last pause in these readings.
    readings_since: HostNanos,
    /// The loss of the pulse counter was reported.
    has_lost_counter: bool,
    /// Why there are no counts of the end.
    counts_failed: Option<String>,
}

enum Run {
    Running(PulseRun),
    Stopped(StoppedRun),
}

/// A group that was counted and judged.
pub(crate) struct JudgedGroup {
    /// Names it in every later question about its pairing.
    pub name: CaptureGroups,
    pub end: Option<PairingEnd>,
    /// Images that cannot be paired because of their own time. This is judged for
    /// every frame, because the pairing check names one cause and ends with it.
    pub untimed: Vec<Fault>,
    /// This group is the first to show that pulses and frames contradict each other.
    pub contradiction: Option<Fault>,
}

/// The end of trustworthy pairing.
#[derive(Debug)]
pub(crate) struct PairingEnd {
    /// Nothing if single frames say why, because they are lost or have no time.
    /// These are reported for themselves. The groups after this may still be
    /// paired correctly, but nobody can tell.
    pub fault: Option<Fault>,
    pub first_group: u64,
    /// For `first_group` and those after it, whether the frame of every camera
    /// is known to belong to the group. Later groups have no such frame.
    pub on_time: Vec<Vec<bool>>,
}

impl Pairing {
    pub fn begin(start: AcquisitionStart) -> Result<Self, StartRefused> {
        let AcquisitionStart {
            capture,
            frame_rate,
            cameras,
            baseline,
            baseline_read,
            ..
        } = start;
        let mut run = PulseRun::begin(capture, frame_rate, &cameras, baseline, baseline_read)?;
        // Any reading tells why the counter is lost. The run is not used then.
        if run.is_counter_lost()
            && let Err(Refused::Failed(error)) = run.read_pulses(PulseReading {
                capture,
                pulse_count: 0,
                began: baseline_read,
                ended: baseline_read,
            })
        {
            return Err(StartRefused::NotCountable(error));
        }
        Ok(Self {
            capture,
            period_ns: frame_rate.period_ns(),
            last_times: vec![None; cameras.len()],
            is_clock_wrong: false,
            longest_wait: PulseRun::longest_wait(frame_rate),
            run: Some(Run::Running(run)),
            last_received: baseline_read,
            last_reading: baseline_read,
            readings_since: baseline_read,
            has_lost_counter: false,
            counts_failed: None,
        })
    }

    pub const fn capture(&self) -> CaptureId {
        self.capture
    }

    /// Refuses what belongs to another acquisition.
    pub fn accept(&self, received: CaptureId) -> Result<(), OtherCapture> {
        if received == self.capture {
            return Ok(());
        }
        Err(OtherCapture {
            expected: self.capture,
            received,
        })
    }

    fn run(&self) -> &PulseRun {
        match &self.run {
            Some(Run::Running(run)) => run,
            Some(Run::Stopped(run)) => run,
            None => unreachable!("stop_generator puts the run back"),
        }
    }

    fn run_mut(&mut self) -> &mut PulseRun {
        match &mut self.run {
            Some(Run::Running(run)) => run,
            Some(Run::Stopped(run)) => run,
            None => unreachable!("stop_generator puts the run back"),
        }
    }

    /// The first group that may be part of a segment.
    pub fn first_recordable_group(&self) -> u64 {
        self.run().confirmed().start
    }

    /// Judges the next group. The run counts every frame, also after its first
    /// fault. That fault is returned once.
    ///
    /// `invalid` says why the group cannot follow the ones before it, whose last frames
    /// are `last_frames`.
    pub fn observe<H>(
        &mut self,
        group: &Group<H>,
        invalid: Option<&InvalidGroup>,
        last_frames: &[LastFrame],
        camera_ids: &[String],
    ) -> Result<JudgedGroup, OtherCapture> {
        // First of all, because the times of another acquisition say nothing about the clock.
        self.accept(group.capture)?;
        let had_fault = self.run().fault().is_some();
        let frames = match invalid {
            // Nobody knows which cameras these frames are from.
            Some(InvalidGroup::CameraCount { .. }) => &[],
            Some(InvalidGroup::ReceiveTime { .. }) | None => group.frames.as_slice(),
        };
        self.is_clock_wrong |= frames.iter().zip(&self.last_times).any(|(frame, &last)| {
            let time = frame.as_ref().and_then(known_time);
            time.is_some() && time <= last
        });
        let is_clock_right = !self.is_clock_wrong;
        let deliveries = frames.iter().zip(last_frames).map(|(frame, last)| {
            let frame = Facts::of(frame.as_ref()?);
            Some(Delivery {
                // An unknown number belongs to a lost image, which is reported anyway. Its
                // frame counts nevertheless. But there may have been none, so its time proves
                // nothing, and without a time the counts of the end do not either.
                number: frame.frame_id.or(last.next_id()).unwrap_or_default(),
                timestamp_ns: frame
                    .frame_id
                    .and(frame.timestamp_ns)
                    .filter(|_| is_clock_right),
            })
        });
        let mut deliveries: Vec<_> = deliveries.collect();
        deliveries.resize(camera_ids.len(), None);
        let last_received = match invalid {
            Some(InvalidGroup::ReceiveTime { .. }) => None,
            Some(InvalidGroup::CameraCount { .. }) | None => {
                group.received_ns().max(Some(self.last_received))
            }
        };
        // A frame that seems to have come too early could make a later reading prove a wrong
        // group. After the latest possible time no later reading proves anything.
        let last_received = last_received.unwrap_or(HostNanos(u64::MAX));
        // The time of the next group is not before the unknown one.
        let received = match group.has_receive_times() {
            true => last_received,
            false => HostNanos(u64::MAX),
        };
        let run = self.run_mut();
        let received = run.observe(group.capture, &deliveries, received)?;
        let (name, status, contradiction) = received.into_parts();
        self.last_received = last_received;
        let fault = status.err().filter(|_| !had_fault);
        Ok(JudgedGroup {
            untimed: self.untimed(frames, name.numbers().start, camera_ids),
            contradiction: contradiction.map(|found| self.contradiction_fault(&found, camera_ids)),
            name,
            end: fault.map(|fault| PairingEnd::of(&fault, camera_ids, self.run())),
        })
    }

    /// A damaged frame may have no time, because it is lost anyway.
    fn untimed<H>(
        &mut self,
        frames: &[Option<Received<H>>],
        index: u64,
        camera_ids: &[String],
    ) -> Vec<Fault> {
        let mut without_time = Vec::new();
        let mut went_back = Vec::new();
        let mut evidence = GroupEvidence {
            group: index,
            frames: Vec::new(),
        };
        let frames = frames.iter().zip(&mut self.last_times);
        for (camera, (frame, last)) in frames.enumerate() {
            let time = frame.as_ref().and_then(known_time);
            let frame = frame.as_ref().map(Facts::of);
            let is_old = time.zip(*last).is_some_and(|(time, last)| time <= last);
            if frame.is_some_and(|frame| frame.damage.is_none()) {
                if time.is_none() {
                    without_time.push(camera);
                } else if is_old {
                    went_back.push(camera);
                }
            }
            let times = time.zip(*last);
            let interval_ns = times.map(|(DeviceNanos(now), DeviceNanos(then))| {
                let interval = i128::from(now) - i128::from(then);
                interval.clamp(i64::MIN.into(), i64::MAX.into()) as i64
            });
            evidence.frames.push(FrameEvidence {
                delivery: frame
                    .and_then(|frame| frame.frame_id)
                    .map(|number| Delivery {
                        number,
                        timestamp_ns: time,
                    }),
                previous_number: None,
                interval_ns,
                lag_ns: None,
                on_time: false,
            });
            *last = time.max(*last);
        }
        let mut causes = Vec::new();
        if !without_time.is_empty() {
            let cameras = without_time;
            causes.push(PairingFaultCause::MissingTimestamp { cameras });
        }
        if !went_back.is_empty() {
            let cameras = went_back;
            causes.push(PairingFaultCause::ClockWentBack { cameras });
        }
        let faults = causes.into_iter().map(|cause| PairingFault {
            cause,
            period_ns: self.period_ns,
            groups: vec![evidence.clone()],
        });
        faults
            .map(|fault| to_fault(&fault, camera_ids, self.run()))
            .collect()
    }

    /// Compares a reading of the pulse counter with the frames. Returns a
    /// contradiction or the loss of the counter if it was not known before.
    pub fn read_pulses(
        &mut self,
        reading: PulseReading,
        camera_ids: &[String],
    ) -> Result<Option<Fault>, Refused<PulseCountError>> {
        let began = reading.began;
        match self.run_mut().read_pulses(reading) {
            Ok(counted) => {
                let pause = Duration::from_nanos(began.0.saturating_sub(self.last_reading.0));
                if pause > self.longest_wait / 8 {
                    self.readings_since = began;
                }
                self.last_reading = began;
                let (_, found) = counted.into_parts();
                Ok(found.map(|found| self.contradiction_fault(&found, camera_ids)))
            }
            Err(Refused::Failed(error)) => match self.new_loss(&error.to_string()) {
                Some(loss) => Ok(Some(loss)),
                None => Err(Refused::Failed(error)),
            },
            Err(other) => Err(other),
        }
    }

    /// The loss of the pulse counter, once.
    fn new_loss(&mut self, reason: &str) -> Option<Fault> {
        let is_lost = self.run().is_counter_lost();
        let was_lost = std::mem::replace(&mut self.has_lost_counter, is_lost);
        (is_lost && !was_lost).then(|| Fault {
            reason: format!("imaWorx Frame Triggers can no longer be counted: {reason}"),
            evidence: FaultEvidence::AcquisitionError {
                error_type: ErrorType::Hardware,
            },
        })
    }

    /// `began` is a time before the generator is told to stop.
    pub fn stop_generator(&mut self, began: HostNanos) {
        self.run = self.run.take().map(|run| match run {
            Run::Running(run) => Run::Stopped(run.stop_generator(began, || ()).0),
            stopped @ Run::Stopped(_) => stopped,
        });
    }

    /// The first counts decide. Until then they can follow after a failure. `read` is
    /// a time after them. Returns a contradiction or the loss of the counter if it was not
    /// known before.
    pub fn end(
        &mut self,
        end: Result<QuietBoundary, NoFinalCounts>,
        read: HostNanos,
        camera_ids: &[String],
    ) -> Result<Option<Fault>, EndRefused> {
        let Some(Run::Stopped(run)) = &mut self.run else {
            return Err(EndRefused::StillRunning);
        };
        let end = match end {
            Ok(end) => Ok(end),
            Err(NoFinalCounts::Unsettled(unsettled)) => Err(unsettled),
            Err(NoFinalCounts::Failed { capture, error }) => {
                self.accept(capture)?;
                self.counts_failed.get_or_insert(error);
                return Ok(None);
            }
        };
        let (_, found) = run.stop(end, read)?.into_parts();
        let contradiction = found.map(|found| self.contradiction_fault(&found, camera_ids));
        let audit = self.run().audit().map(|audit| audit.summary(camera_ids));
        let loss = self.new_loss(&audit.unwrap_or_default());
        Ok(contradiction.or(loss))
    }

    /// Whether the generator was not told to stop yet.
    pub const fn is_running(&self) -> bool {
        matches!(self.run, Some(Run::Running(_)))
    }

    pub fn has_ended(&self) -> bool {
        self.counts_failed.is_some() || self.run().audit().is_some()
    }

    /// Only this contradiction can be replaced when a late group arrives.
    pub fn frames_missing(&self) -> bool {
        matches!(
            self.run().contradiction(),
            Some(Contradiction::FramesMissing { .. })
        )
    }

    /// How pulses and frames contradict each other, if that is known.
    pub fn contradiction(&self, camera_ids: &[String]) -> Option<String> {
        let contradiction = self.run().contradiction();
        contradiction.map(|contradiction| contradiction.reason(camera_ids))
    }

    fn contradiction_fault(&self, found: &Contradiction, camera_ids: &[String]) -> Fault {
        Fault {
            reason: found.reason(camera_ids),
            // It is not about the frames of one group.
            evidence: FaultEvidence::FrameTriggerCorrespondence(CorrespondenceFault {
                corroborated_skips: Vec::new(),
                frame_intervals_ns: [].into(),
                frame_period_ns: self.period_ns.unsigned_abs(),
                frame_ids: [].into(),
                frame_timestamps_ns: [].into(),
            }),
        }
    }

    /// Whether a segment whose last group was received then has waited too long for its
    /// proof. The time of the newest group counts, because a group that is still queued
    /// may prove it. Without pulses only the counts of the end can come, whenever that is.
    ///
    /// Only readings of the pulse counter prove something, so after a pause in them the time
    /// begins again. If they do not come at all, it ends all the same.
    pub fn has_waited_too_long(&self, last_received: HostNanos) -> bool {
        let between = |from: HostNanos, to: HostNanos| to.0.saturating_sub(from.0);
        let waited = Duration::from_nanos(between(last_received, self.last_received));
        let until = self.last_received.min(self.last_reading);
        let read = Duration::from_nanos(between(last_received.max(self.readings_since), until));
        self.is_running()
            && (read > self.longest_wait || waited > self.longest_wait + LONGEST_PAUSE)
    }

    /// Everything that speaks against the pairing of these groups, or nothing
    /// while something that is still to come will tell.
    pub fn objections(&self, groups: &CaptureGroups, camera_ids: &[String]) -> Option<Vec<String>> {
        let run = self.run();
        Some(match run.judge(groups) {
            Ok(SegmentProof::Proven) => Vec::new(),
            Ok(SegmentProof::Open) => {
                let reason = match (run.audit(), &self.counts_failed) {
                    (Some(audit), _) => audit.summary(camera_ids),
                    (None, Some(error)) => error.clone(),
                    (None, None) => return None,
                };
                vec![unconfirmed(&reason)]
            }
            Ok(SegmentProof::Refuted) => {
                let proven = run.confirmed().end.min(run.compared_groups());
                refutation(self.contradiction(camera_ids), proven, groups.numbers())
            }
            Err(error) => vec![format!(
                "Frame Trigger correspondence could not be judged: {error}"
            )],
        })
    }

    /// The objection against a segment that has waited too long.
    pub fn never_proven(&self) -> String {
        unconfirmed("nothing proved it in time after the last frame")
    }
}

/// Drivers report an unknown time as 0.
fn known_time<H>(frame: &Received<H>) -> Option<DeviceNanos> {
    let time = Facts::of(frame).timestamp_ns;
    time.filter(|&DeviceNanos(ns)| ns > 0)
}

/// Why these groups are refuted. The timestamps and the counter show that those before
/// `proven` are right.
fn refutation(contradiction: Option<String>, proven: u64, groups: Range<u64>) -> Vec<String> {
    let doubt = (proven < groups.end).then(|| {
        format!(
            "Frame Trigger correspondence is not proven from position {} on",
            proven.saturating_sub(groups.start)
        )
    });
    let mut reasons: Vec<_> = contradiction.into_iter().chain(doubt).collect();
    if reasons.is_empty() {
        // Without a reason the groups would look proven.
        reasons.push("Frame Trigger correspondence is refuted".into());
    }
    reasons
}

fn unconfirmed(reason: &str) -> String {
    format!("Frame Trigger correspondence could not be confirmed: {reason}")
}

impl PairingEnd {
    fn of(fault: &PairingFault, camera_ids: &[String], run: &PulseRun) -> Self {
        let is_explained = match &fault.cause {
            PairingFaultCause::DeliveryNumber { .. }
            | PairingFaultCause::MissingCamera { .. }
            | PairingFaultCause::MissingTimestamp { .. }
            | PairingFaultCause::ClockWentBack { .. } => true,
            PairingFaultCause::DifferentFrameTriggers { .. }
            | PairingFaultCause::UnexplainedInterval
            | PairingFaultCause::WrongTimeBase => false,
        };
        let on_time = |group: &GroupEvidence| group.frames.iter().map(|f| f.on_time).collect();
        Self {
            fault: (!is_explained).then(|| to_fault(fault, camera_ids, run)),
            first_group: fault.first_group(),
            on_time: fault.groups.iter().map(on_time).collect(),
        }
    }
}

/// A fault can take several groups to recognise. The logged intervals are
/// those of the first doubtful group, which need not be where every camera
/// began to lag. A later count can only spare earlier recordings if the pulse
/// comparison cleared the whole prefix and the lag started here.
fn corroborated_skips(fault: &PairingFault, camera_ids: &[String], run: &PulseRun) -> Vec<String> {
    let PairingFaultCause::DifferentFrameTriggers { cameras } = &fault.cause else {
        return Vec::new();
    };
    let first = fault.first_group();
    if first < run.confirmed().start
        || run.compared_groups() != first
        || run.contradiction().is_some()
        || run.is_counter_lost()
    {
        return Vec::new();
    }
    let late = |camera: &usize| {
        fault.groups.iter().all(|group| {
            group.frames[*camera]
                .lag_ns
                .is_some_and(|lag| i128::from(lag) * 2 >= i128::from(fault.period_ns))
        })
    };
    cameras
        .iter()
        .copied()
        .filter(late)
        .map(|camera| camera_ids[camera].clone())
        .collect()
}

/// A camera without a value is left out, because these facts have no word for an
/// unknown time.
fn to_fault(fault: &PairingFault, camera_ids: &[String], run: &PulseRun) -> Fault {
    let frames = || camera_ids.iter().cloned().zip(&fault.groups[0].frames);
    Fault {
        reason: fault.reason(camera_ids),
        evidence: FaultEvidence::FrameTriggerCorrespondence(CorrespondenceFault {
            corroborated_skips: corroborated_skips(fault, camera_ids, run),
            frame_intervals_ns: frames()
                .filter_map(|(id, frame)| Some((id, frame.interval_ns?)))
                .collect(),
            frame_period_ns: fault.period_ns.unsigned_abs(),
            frame_ids: frames()
                .map(|(id, frame)| (id, frame.delivery.map(|delivery| delivery.number)))
                .collect(),
            frame_timestamps_ns: frames()
                .filter_map(|(id, frame)| Some((id, frame.delivery?.timestamp_ns?)))
                .collect(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The judgement and its reasons come from different questions to the pulse run.
    #[test]
    fn a_refuted_segment_never_looks_proven() {
        let doubt = "Frame Trigger correspondence is not proven from position 2 on";
        for (contradiction, proven, expected) in [
            (Some("counts"), 7, vec!["counts", doubt]),
            (Some("counts"), 9, vec!["counts"]),
            (None, 7, vec![doubt]),
            (None, 9, vec!["Frame Trigger correspondence is refuted"]),
        ] {
            let contradiction = contradiction.map(Into::into);
            assert_eq!(refutation(contradiction, proven, 5..9), expected);
        }
    }
}
