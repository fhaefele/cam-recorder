//! The only place that asks `cam-recorder-timing` about the pairing of frames.

use crate::{AcquisitionStart, Group};
use cam_recorder_events::{CorrespondenceFault, DeviceNanos, Fault, FaultEvidence};
use cam_recorder_timing::{
    Delivery, GroupEvidence, PairingFault, PairingFaultCause, PulseCountError, PulseRun,
    QuietBoundary, SegmentProof, WrongBaseline,
};
use std::{ops::Range, time::Duration};

/// What is known about the pairing of one acquisition.
pub(crate) struct Pairing {
    run: PulseRun,
    /// Whether pulses and frames were compared at the end, or why not.
    ended: Option<Result<(), String>>,
}

/// The end of trustworthy pairing.
#[derive(Debug)]
pub(crate) struct PairingEnd {
    /// Nothing if the frames themselves say why, because they are lost. Then the
    /// groups after this may still be paired correctly, but nobody can tell.
    pub fault: Option<Fault>,
    pub first_group: u64,
    /// For `first_group` and those after it, whether the frame of every camera
    /// is known to belong to the group. Later groups have no such frame.
    pub on_time: Vec<Vec<bool>>,
}

impl Pairing {
    pub fn begin(start: AcquisitionStart) -> Result<Self, WrongBaseline> {
        Ok(Self {
            run: PulseRun::begin(start.frame_rate, &start.cameras, start.baseline)?,
            ended: None,
        })
    }

    /// The first group that may be part of a segment.
    pub fn first_recordable_group(&self) -> u64 {
        self.run.pairing().confirmed().start
    }

    /// Judges the next group. The run counts every frame, also after its first
    /// fault. That fault is returned once.
    pub fn observe<H>(&mut self, group: &Group<H>, camera_ids: &[String]) -> Option<PairingEnd> {
        let had_fault = self.run.pairing().fault().is_some();
        let deliveries = group.frames.iter().map(|frame| {
            frame.as_ref().map(|frame| Delivery {
                number: frame.frame_id,
                timestamp_ns: frame.timestamp_ns.map(|DeviceNanos(ns)| ns),
            })
        });
        let deliveries: Vec<_> = deliveries.collect();
        let fault = self.run.observe(&deliveries).err()?;
        (!had_fault).then(|| PairingEnd::of(&fault, group, camera_ids))
    }

    pub fn sample_pulses(&mut self, count: u64, elapsed: Duration) -> Result<u64, PulseCountError> {
        self.run.sample_pulses(count, elapsed)
    }

    /// The first call counts.
    pub fn end(&mut self, end: Result<QuietBoundary, String>, elapsed: Duration) {
        if self.ended.is_none() {
            self.ended = Some(end.map(|end| {
                self.run.stop(Ok(end), elapsed);
            }));
        }
    }

    pub const fn has_ended(&self) -> bool {
        self.ended.is_some()
    }

    /// How the counts of pulses and frames contradict the timestamps.
    pub fn contradiction(&self, camera_ids: &[String]) -> Option<String> {
        self.run
            .has_contradiction()
            .then(|| self.comparison(camera_ids))
    }

    fn comparison(&self, camera_ids: &[String]) -> String {
        match (&self.ended, self.run.audit()) {
            (Some(Err(reason)), _) => reason.clone(),
            (_, Some(audit)) => audit.summary(camera_ids),
            (_, None) => "Frame Triggers and frames were not compared".into(),
        }
    }

    /// Everything that speaks against the pairing of these groups, or nothing
    /// while something that is still to come will tell.
    pub fn objections(&self, groups: Range<u64>, camera_ids: &[String]) -> Option<Vec<String>> {
        let contradiction = self.contradiction(camera_ids).map(|counts| {
            format!(
                "Frame Trigger correspondence is refuted, because the counts contradict \
                 the timestamps: {counts}"
            )
        });
        let mut objections = Vec::from_iter(contradiction);
        if groups.is_empty() {
            return Some(objections);
        }
        let fault = self.run.pairing().fault();
        let doubtful = fault
            .map(PairingFault::first_group)
            .filter(|&n| n < groups.end);
        match self.run.judge(groups.clone()) {
            Ok(SegmentProof::Proven) => {}
            Ok(SegmentProof::Open) if self.ended.is_none() => return None,
            Ok(SegmentProof::Open) => objections.push(format!(
                "Frame Trigger correspondence could not be confirmed: {}",
                self.comparison(camera_ids)
            )),
            Ok(SegmentProof::Refuted) => {
                if let Some(first) = doubtful {
                    objections.push(format!(
                        "Frame Trigger correspondence is not proven from position {} on",
                        first.saturating_sub(groups.start)
                    ));
                } else if objections.is_empty() {
                    objections.push("Frame Trigger correspondence is refuted".into());
                }
            }
            Err(error) => objections.push(format!(
                "Frame Trigger correspondence could not be judged: {error}"
            )),
        }
        Some(objections)
    }
}

impl PairingEnd {
    fn of<H>(fault: &PairingFault, group: &Group<H>, camera_ids: &[String]) -> Self {
        let is_damaged = |&camera: &usize| {
            let frame = group.frames[camera].as_ref();
            frame.is_some_and(|frame| frame.image.is_err())
        };
        let is_explained = match &fault.cause {
            PairingFaultCause::DeliveryNumber { .. } | PairingFaultCause::MissingCamera { .. } => {
                true
            }
            PairingFaultCause::MissingTimestamp { cameras }
            | PairingFaultCause::ClockWentBack { cameras } => cameras.iter().all(is_damaged),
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
