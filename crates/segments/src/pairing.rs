//! The only place that asks `cam-recorder-timing` about the pairing of frames.

use crate::{AcquisitionStart, Group, NoFinalCounts};
use cam_recorder_events::{CorrespondenceFault, DeviceNanos, Fault, FaultEvidence};
use cam_recorder_timing::{
    CaptureGroups, CaptureId, Delivery, GroupEvidence, OtherCapture, PairingFault,
    PairingFaultCause, PulseCountError, PulseRun, QuietBoundary, Refused, SegmentProof,
    WrongBoundary,
};
use std::time::Duration;

/// What is known about the pairing of one acquisition.
pub(crate) struct Pairing {
    capture: CaptureId,
    run: PulseRun,
    /// Why there are no counts of the end.
    counts_failed: Option<String>,
}

/// A group that was counted and judged.
pub(crate) struct JudgedGroup {
    /// Names it in every later question about its pairing.
    pub name: CaptureGroups,
    pub end: Option<PairingEnd>,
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
    pub fn begin(start: AcquisitionStart) -> Result<Self, WrongBoundary> {
        let AcquisitionStart {
            capture,
            frame_rate,
            cameras,
            baseline,
            ..
        } = start;
        Ok(Self {
            capture,
            run: PulseRun::begin(capture, frame_rate, &cameras, baseline)?,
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

    /// The first group that may be part of a segment.
    pub fn first_recordable_group(&self) -> u64 {
        self.run.pairing().confirmed().start
    }

    /// Judges the next group. The run counts every frame, also after its first
    /// fault. That fault is returned once.
    pub fn observe<H>(
        &mut self,
        group: &Group<H>,
        camera_ids: &[String],
    ) -> Result<JudgedGroup, OtherCapture> {
        let had_fault = self.run.pairing().fault().is_some();
        let deliveries = group.frames.iter().map(|frame| {
            frame.as_ref().map(|frame| Delivery {
                number: frame.frame_id,
                timestamp_ns: frame.timestamp_ns.map(|DeviceNanos(ns)| ns),
            })
        });
        let mut deliveries: Vec<_> = deliveries.collect();
        // A group with another number of cameras ends the session anyway.
        deliveries.resize(camera_ids.len(), None);
        let received = self.run.observe(group.capture, &deliveries)?;
        let fault = received.status.err().filter(|_| !had_fault);
        Ok(JudgedGroup {
            name: received.group,
            end: fault.map(|fault| PairingEnd::of(&fault, group, camera_ids)),
        })
    }

    pub fn sample_pulses(
        &mut self,
        capture: CaptureId,
        count: u64,
        elapsed: Duration,
    ) -> Result<u64, Refused<PulseCountError>> {
        self.run.sample_pulses(capture, count, elapsed)
    }

    /// The first counts decide. Until then they can follow after a failure.
    pub fn end(
        &mut self,
        end: Result<QuietBoundary, NoFinalCounts>,
        elapsed: Duration,
    ) -> Result<(), WrongBoundary> {
        let end = match end {
            Ok(end) => Ok(end),
            Err(NoFinalCounts::Unsettled(unsettled)) => Err(unsettled),
            Err(NoFinalCounts::Failed { capture, error }) => {
                self.accept(capture)?;
                self.counts_failed.get_or_insert(error);
                return Ok(());
            }
        };
        self.run.stop(end, elapsed).map(|_| ())
    }

    pub const fn has_ended(&self) -> bool {
        self.counts_failed.is_some() || self.run.audit().is_some()
    }

    /// How the counts of pulses and frames contradict the received frames.
    pub fn contradiction(&self, camera_ids: &[String]) -> Option<String> {
        self.run
            .has_contradiction()
            .then(|| self.comparison(camera_ids))
    }

    fn comparison(&self, camera_ids: &[String]) -> String {
        match (self.run.audit(), &self.counts_failed) {
            (Some(audit), _) => audit.summary(camera_ids),
            (None, Some(error)) => error.clone(),
            (None, None) => "Frame Triggers and frames were not compared".into(),
        }
    }

    /// Everything that speaks against the pairing of these groups, or nothing
    /// while something that is still to come will tell.
    pub fn objections(
        &self,
        groups: Option<&CaptureGroups>,
        camera_ids: &[String],
    ) -> Option<Vec<String>> {
        let Some(groups) = groups.filter(|groups| !groups.numbers().is_empty()) else {
            return Some(self.refutation(camera_ids).into_iter().collect());
        };
        Some(match self.run.judge(groups) {
            Ok(SegmentProof::Proven) => Vec::new(),
            Ok(SegmentProof::Open) if !self.has_ended() => return None,
            Ok(SegmentProof::Open) => vec![format!(
                "Frame Trigger correspondence could not be confirmed: {}",
                self.comparison(camera_ids)
            )],
            Ok(SegmentProof::Refuted) => {
                let numbers = groups.numbers();
                let doubt = self.run.pairing().fault().map(PairingFault::first_group);
                let doubt = doubt.filter(|&first| first < numbers.end).map(|first| {
                    format!(
                        "Frame Trigger correspondence is not proven from position {} on",
                        first.saturating_sub(numbers.start)
                    )
                });
                let mut objections: Vec<_> = self
                    .refutation(camera_ids)
                    .into_iter()
                    .chain(doubt)
                    .collect();
                if objections.is_empty() {
                    objections.push("Frame Trigger correspondence is refuted".into());
                }
                objections
            }
            Err(error) => vec![format!(
                "Frame Trigger correspondence could not be judged: {error}"
            )],
        })
    }

    fn refutation(&self, camera_ids: &[String]) -> Option<String> {
        self.contradiction(camera_ids).map(|counts| {
            format!(
                "Frame Trigger correspondence is refuted, because the counts contradict \
                 the received frames: {counts}"
            )
        })
    }
}

impl PairingEnd {
    fn of<H>(fault: &PairingFault, group: &Group<H>, camera_ids: &[String]) -> Self {
        let is_damaged = |&camera: &usize| {
            let frame = group.frames.get(camera).and_then(Option::as_ref);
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
