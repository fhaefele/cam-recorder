//! The only place that asks `cam-recorder-timing` about the pairing of frames.

use crate::{AcquisitionStart, EndRefused, Group, NoFinalCounts};
use cam_recorder_events::{CorrespondenceFault, DeviceNanos, Fault, FaultEvidence};
use cam_recorder_timing::{
    CaptureGroups, CaptureId, Delivery, FrameEvidence, GroupEvidence, OtherCapture, PairingFault,
    PairingFaultCause, PulseCountError, PulseReading, PulseRun, QuietBoundary, Refused,
    SegmentProof, StoppedRun, WrongBoundary,
};
use std::{
    ops::Deref,
    time::{Duration, Instant},
};

/// What is known about the pairing of one acquisition.
pub(crate) struct Pairing {
    capture: CaptureId,
    /// Only empty while the generator is being stopped.
    run: Option<Run>,
    longest_wait: Duration,
    period_ns: i64,
    /// The last known time of each camera.
    last_times: Vec<Option<DeviceNanos>>,
    /// Why there are no counts of the end.
    counts_failed: Option<String>,
    /// How pulses and frames contradict each other.
    contradiction: Option<String>,
}

enum Run {
    Running(PulseRun),
    Stopped(StoppedRun),
}

impl Deref for Run {
    type Target = PulseRun;

    fn deref(&self) -> &PulseRun {
        match self {
            Self::Running(run) => run,
            Self::Stopped(run) => run,
        }
    }
}

/// A group that was counted and judged.
pub(crate) struct JudgedGroup {
    /// Names it in every later question about its pairing.
    pub name: CaptureGroups,
    pub end: Option<PairingEnd>,
    /// Images that cannot be paired because of their own time. This is judged for
    /// every frame, because the pairing check names one cause and ends with it.
    pub untimed: Vec<Fault>,
    /// Pulses and frames contradict each other since this group.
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
    pub fn begin(start: AcquisitionStart) -> Result<Self, WrongBoundary> {
        let AcquisitionStart {
            capture,
            frame_rate,
            cameras,
            baseline,
            baseline_read,
            ..
        } = start;
        Ok(Self {
            capture,
            period_ns: frame_rate.period_ns(),
            last_times: vec![None; cameras.len()],
            longest_wait: PulseRun::longest_wait(frame_rate),
            run: Some(Run::Running(PulseRun::begin(
                capture,
                frame_rate,
                &cameras,
                baseline,
                baseline_read,
            )?)),
            counts_failed: None,
            contradiction: None,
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
        let run = self.run.as_ref();
        run.expect("stop_generator puts the run back")
    }

    fn run_mut(&mut self) -> &mut PulseRun {
        match self.run.as_mut() {
            Some(Run::Running(run)) => run,
            Some(Run::Stopped(run)) => run,
            None => unreachable!("stop_generator puts the run back"),
        }
    }

    /// The first group that may be part of a segment.
    pub fn first_recordable_group(&self) -> u64 {
        self.run().pairing().confirmed().start
    }

    /// Judges the next group. The run counts every frame, also after its first
    /// fault. That fault is returned once.
    pub fn observe<H>(
        &mut self,
        group: &Group<H>,
        camera_ids: &[String],
    ) -> Result<JudgedGroup, OtherCapture> {
        let had_fault = self.run().pairing().fault().is_some();
        let deliveries = group.frames.iter().map(|frame| {
            frame.as_ref().map(|frame| Delivery {
                number: frame.frame_id,
                timestamp_ns: frame.timestamp_ns.map(|DeviceNanos(ns)| ns),
            })
        });
        let mut deliveries: Vec<_> = deliveries.collect();
        // A group with another number of cameras ends the session anyway.
        deliveries.resize(camera_ids.len(), None);
        let run = self.run_mut();
        let received = run.observe(group.capture, &deliveries, group.received)?;
        let fault = received.status.err().filter(|_| !had_fault);
        Ok(JudgedGroup {
            untimed: self.untimed(group, received.group.numbers().start, camera_ids),
            contradiction: self.new_contradiction(camera_ids),
            name: received.group,
            end: fault.map(|fault| PairingEnd::of(&fault, camera_ids)),
        })
    }

    /// A damaged frame may have no time, because it is lost anyway.
    fn untimed<H>(&mut self, group: &Group<H>, index: u64, camera_ids: &[String]) -> Vec<Fault> {
        let mut without_time = Vec::new();
        let mut went_back = Vec::new();
        let mut evidence = GroupEvidence {
            group: index,
            frames: Vec::new(),
        };
        let frames = group.frames.iter().zip(&mut self.last_times);
        for ((frame, last), id) in frames.zip(camera_ids) {
            // Drivers report an unknown time as 0.
            let time = frame.as_ref().and_then(|frame| frame.timestamp_ns);
            let time = time.filter(|&DeviceNanos(ns)| ns > 0);
            let is_old = time.zip(*last).is_some_and(|(time, last)| time <= last);
            if frame.as_ref().is_some_and(|frame| frame.image.is_ok()) {
                if time.is_none() {
                    without_time.push(id.as_str());
                } else if is_old {
                    went_back.push(id.as_str());
                }
            }
            let interval_ns = time
                .zip(*last)
                .map(|(DeviceNanos(now), DeviceNanos(then))| {
                    let interval = i128::from(now) - i128::from(then);
                    interval.clamp(i64::MIN.into(), i64::MAX.into()) as i64
                });
            evidence.frames.push(FrameEvidence {
                delivery: frame.as_ref().map(|frame| Delivery {
                    number: frame.frame_id,
                    timestamp_ns: time.map(|DeviceNanos(ns)| ns),
                }),
                previous_number: None,
                interval_ns,
                lag_ns: None,
                on_time: false,
            });
            *last = time.or(*last);
        }
        let problems = [
            ("missing FG timestamp", without_time),
            ("FG timestamp did not advance", went_back),
        ];
        let problems = problems.into_iter().filter(|(_, ids)| !ids.is_empty());
        let faults = problems.map(|(problem, ids)| Fault {
            reason: format!(
                "imaWorx cannot verify Frame Trigger correspondence: {problem} for {}",
                ids.join(", ")
            ),
            evidence: FaultEvidence::FrameTriggerCorrespondence(correspondence(
                &evidence,
                self.period_ns,
                camera_ids,
            )),
        });
        faults.collect()
    }

    /// Compares a reading of the pulse counter with the frames. Returns a
    /// contradiction that was not known before.
    pub fn read_pulses(
        &mut self,
        reading: PulseReading,
        camera_ids: &[String],
    ) -> Result<Option<Fault>, Refused<PulseCountError>> {
        self.run_mut().read_pulses(reading)?;
        Ok(self.new_contradiction(camera_ids))
    }

    /// `began` is a time before the generator is told to stop.
    pub fn stop_generator(&mut self, began: Instant) {
        self.run = self.run.take().map(|run| match run {
            Run::Running(run) => Run::Stopped(run.stop_generator(began, || ()).0),
            stopped @ Run::Stopped(_) => stopped,
        });
    }

    /// The first counts decide. Until then they can follow after a failure. `read` is
    /// a time after them. Returns a contradiction that was not known before.
    pub fn end(
        &mut self,
        end: Result<QuietBoundary, NoFinalCounts>,
        read: Instant,
        camera_ids: &[String],
    ) -> Result<Option<Fault>, EndRefused> {
        let end = match end {
            Ok(end) => Ok(end),
            Err(NoFinalCounts::Unsettled(unsettled)) => Err(unsettled),
            Err(NoFinalCounts::Failed { capture, error }) => {
                self.accept(capture)?;
                self.counts_failed.get_or_insert(error);
                return Ok(None);
            }
        };
        let Some(Run::Stopped(run)) = &mut self.run else {
            return Err(EndRefused::StillRunning);
        };
        let _ = run.stop(end, read)?;
        Ok(self.new_contradiction(camera_ids))
    }

    pub fn has_ended(&self) -> bool {
        self.counts_failed.is_some() || self.run().audit().is_some()
    }

    /// How pulses and frames contradict each other, if that is known.
    pub fn contradiction(&self) -> Option<String> {
        self.contradiction.clone()
    }

    fn new_contradiction(&mut self, camera_ids: &[String]) -> Option<Fault> {
        if self.contradiction.is_some() || !self.run().has_contradiction() {
            return None;
        }
        let reason = match self.run().audit() {
            Some(audit) => format!(
                "the counts contradict the received frames: {}",
                audit.summary(camera_ids)
            ),
            None => "a frame had ended before its Frame Trigger was counted".into(),
        };
        let reason = format!("Frame Trigger correspondence is refuted, because {reason}");
        self.contradiction = Some(reason.clone());
        Some(Fault {
            reason,
            // It is not about certain frames.
            evidence: FaultEvidence::FrameTriggerCorrespondence(CorrespondenceFault {
                frame_intervals_ns: [].into(),
                frame_period_ns: self.period_ns.unsigned_abs(),
                frame_ids: [].into(),
                frame_timestamps_ns: [].into(),
            }),
        })
    }

    /// How long a segment may wait for its proof while pulses run.
    pub const fn longest_wait(&self) -> Duration {
        self.longest_wait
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
                let numbers = groups.numbers();
                let proven = run.pairing().confirmed().end.min(run.compared_groups());
                let doubt = (proven < numbers.end).then(|| {
                    format!(
                        "Frame Trigger correspondence is not proven from position {} on",
                        proven.saturating_sub(numbers.start)
                    )
                });
                let mut objections: Vec<_> =
                    self.contradiction().into_iter().chain(doubt).collect();
                if objections.is_empty() {
                    // Without a reason it would look proven.
                    objections.push("Frame Trigger correspondence is refuted".into());
                }
                objections
            }
            Err(error) => vec![format!(
                "Frame Trigger correspondence could not be judged: {error}"
            )],
        })
    }

    /// The objection against a segment that has waited too long.
    pub fn never_proven(&self) -> String {
        let seconds = self.longest_wait.as_secs_f64();
        unconfirmed(&format!(
            "nothing proved it within {seconds:.3} s after the last frame"
        ))
    }
}

fn unconfirmed(reason: &str) -> String {
    format!("Frame Trigger correspondence could not be confirmed: {reason}")
}

impl PairingEnd {
    fn of(fault: &PairingFault, camera_ids: &[String]) -> Self {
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
            fault: (!is_explained).then(|| Fault {
                reason: fault.reason(camera_ids),
                evidence: FaultEvidence::FrameTriggerCorrespondence(correspondence(
                    &fault.groups[0],
                    fault.period_ns,
                    camera_ids,
                )),
            }),
            first_group: fault.first_group(),
            on_time: fault.groups.iter().map(on_time).collect(),
        }
    }
}

/// A camera without a value is left out, because these facts have no word for an
/// unknown time.
fn correspondence(
    group: &GroupEvidence,
    period_ns: i64,
    camera_ids: &[String],
) -> CorrespondenceFault {
    let frames = || camera_ids.iter().cloned().zip(&group.frames);
    CorrespondenceFault {
        frame_intervals_ns: frames()
            .filter_map(|(id, frame)| Some((id, frame.interval_ns?)))
            .collect(),
        frame_period_ns: period_ns.unsigned_abs(),
        frame_ids: frames()
            .map(|(id, frame)| (id, frame.delivery.map(|delivery| delivery.number)))
            .collect(),
        frame_timestamps_ns: frames()
            .filter_map(|(id, frame)| Some((id, DeviceNanos(frame.delivery?.timestamp_ns?))))
            .collect(),
    }
}
