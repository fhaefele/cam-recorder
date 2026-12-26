//! The only place that asks `cam-recorder-timing` about the pairing of frames.

use crate::{Group, fault::Finding};
use cam_recorder_events::{
    CorrespondenceFault, DeviceNanos, ErrorType, Fault, FaultEvidence, FrameIdSource, FrameSource,
    FrameStatus, ObservationFault,
};
use cam_recorder_timing::{
    AuditDecision, CameraTiming, Delivery, FrameRate, GroupEvidence, PairingFault,
    PairingFaultCause, PairingMonitor, SegmentProof, judge_segment,
};
use std::ops::Range;

/// What is known about the pairing of one acquisition.
pub(crate) struct Pairing {
    monitor: PairingMonitor,
    /// The comparison of pulses and frames at the end, or why there is none.
    audit: Option<Result<AuditDecision, String>>,
}

/// Whether the groups of a segment are paired correctly, as far as is known now.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Proof {
    Proven,
    /// No. A fault in these groups or before them was reported.
    Faulty,
    /// No, or it will never be known.
    Unproven(String),
}

impl Pairing {
    pub fn new(rate: FrameRate, cameras: &[CameraTiming]) -> Self {
        Self {
            monitor: PairingMonitor::new(rate, cameras),
            audit: None,
        }
    }

    /// The first group that may be part of a segment.
    pub fn first_recordable_group(&self) -> u64 {
        self.monitor.confirmed().start
    }

    /// Judges the next group. Returns the first fault once, and every later group
    /// that lacks a camera.
    pub fn observe<H>(&mut self, group: &Group<H>, camera_ids: &[String]) -> Option<Finding> {
        if self.monitor.fault().is_some() {
            return Finding::of_missing(group, camera_ids);
        }
        let deliveries = group.frames.iter().map(|frame| {
            frame.as_ref().map(|frame| Delivery {
                number: frame.frame_id,
                timestamp_ns: frame.timestamp_ns.map(|DeviceNanos(ns)| ns),
            })
        });
        let deliveries: Vec<_> = deliveries.collect();
        let fault = self.monitor.observe(&deliveries).err()?;
        Some(Finding::of(&fault, camera_ids))
    }

    /// Returns whether the audit contradicts what was known until now. The first
    /// audit counts.
    pub fn end(&mut self, audit: Result<AuditDecision, String>) -> bool {
        let audit = self.audit.get_or_insert(audit);
        let fault = self.monitor.fault();
        audit
            .as_ref()
            .is_ok_and(|audit| audit.is_integrity_fault(fault))
    }

    pub const fn has_ended(&self) -> bool {
        self.audit.is_some()
    }

    /// Returns nothing while something that is still to come will tell.
    pub fn proof(&self, groups: Range<u64>, camera_ids: &[String]) -> Option<Proof> {
        let audit = self.audit.as_ref();
        let decision = audit.and_then(|audit| audit.as_ref().ok());
        let summary = || match audit {
            Some(Ok(audit)) => audit.summary(camera_ids),
            Some(Err(reason)) => reason.clone(),
            None => "the evidence contradicts itself".into(),
        };
        let fault = self.monitor.fault();
        Some(
            match judge_segment(groups.clone(), &self.monitor, decision) {
                Ok(SegmentProof::Proven) => Proof::Proven,
                Ok(SegmentProof::Open) if audit.is_none() => return None,
                Ok(SegmentProof::Open) => Proof::Unproven(format!(
                    "Frame Trigger correspondence could not be confirmed: {}",
                    summary()
                )),
                Ok(SegmentProof::Refuted)
                    if fault.is_some_and(|fault| fault.first_group() < groups.end) =>
                {
                    Proof::Faulty
                }
                Ok(SegmentProof::Refuted) => Proof::Unproven(format!(
                    "Frame Trigger correspondence is refuted: {}",
                    summary()
                )),
                Err(error) => Proof::Unproven(format!(
                    "Frame Trigger correspondence could not be judged: {error}"
                )),
            },
        )
    }
}

/// Findings about the pairing.
impl Finding {
    fn of_missing<H>(group: &Group<H>, camera_ids: &[String]) -> Option<Self> {
        let frames = camera_ids.iter().zip(&group.frames);
        let missing = frames.filter(|(_, frame)| frame.is_none());
        let missing: Vec<&str> = missing.map(|(id, _)| id.as_str()).collect();
        (!missing.is_empty()).then(|| Self {
            faults: vec![no_frame(format!(
                "no frame before the capture deadline from {}",
                missing.join(", ")
            ))],
            first_group: group.index,
            on_time: Vec::new(),
            can_finish: false,
        })
    }

    fn of(fault: &PairingFault, camera_ids: &[String]) -> Self {
        let reason = fault.reason(camera_ids);
        let with = |evidence| Fault {
            reason: reason.clone(),
            evidence,
        };
        let faults = match &fault.cause {
            PairingFaultCause::DeliveryNumber { cameras } => {
                let newest = fault.groups.last();
                let gaps = cameras.iter().map(|&camera| {
                    let frame = newest.map(|group| group.frames[camera]);
                    with(FaultEvidence::DeliveryIdDiscontinuity(ObservationFault {
                        camera_id: camera_ids[camera].clone(),
                        previous_frame_id: frame.and_then(|frame| frame.previous_number),
                        frame_id: frame.and_then(|frame| Some(frame.delivery?.number)),
                        source: FrameSource::FramegrabberSdk,
                        frame_id_source: FrameIdSource::SdkDmaNumber,
                        status: FrameStatus::Accepted,
                        error_code: None,
                        error_description: None,
                    }))
                });
                gaps.collect()
            }
            PairingFaultCause::MissingCamera { .. } => vec![no_frame(reason.clone())],
            PairingFaultCause::DifferentFrameTriggers { .. }
            | PairingFaultCause::UnexplainedInterval
            | PairingFaultCause::WrongTimeBase
            | PairingFaultCause::MissingTimestamp { .. }
            | PairingFaultCause::ClockWentBack { .. } => {
                let evidence = correspondence(&fault.groups[0], fault.period_ns, camera_ids);
                vec![with(FaultEvidence::FrameTriggerCorrespondence(evidence))]
            }
        };
        let on_time = |group: &GroupEvidence| group.frames.iter().map(|f| f.on_time).collect();
        Self {
            faults,
            first_group: fault.first_group(),
            on_time: fault.groups.iter().map(on_time).collect(),
            can_finish: matches!(fault.cause, PairingFaultCause::DeliveryNumber { .. }),
        }
    }
}

fn no_frame(reason: String) -> Fault {
    Fault {
        reason,
        evidence: FaultEvidence::AcquisitionError {
            error_type: ErrorType::Timeout,
        },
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
