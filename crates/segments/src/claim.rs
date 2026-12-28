use crate::{Loss, SegmentOutcome, acquisition::Evidence};
use cam_recorder_timing::{CaptureGroups, OtherCapture};
use std::ops::Range;

/// What a segment itself says about its outcome. The rest is the evidence of its
/// acquisition, which can still grow.
#[derive(Debug)]
pub(crate) struct Claim {
    /// The groups whose pairing has to be proven, if there are any.
    pub whole_groups: Result<Option<CaptureGroups>, OtherCapture>,
    /// The groups of the frames that each camera kept.
    pub kept: Vec<Range<u64>>,
    /// The group after the last one that was observed for the segment.
    pub end_group: u64,
    /// Lost frames, and a failed acknowledgement.
    pub losses: Vec<Loss>,
    /// Why the window is not full.
    pub ended: Option<String>,
    /// What spoke against the pairing at handoff, plus any missing frames found
    /// at the stop. A later comparison cannot take back this evidence.
    pub objections: Vec<String>,
}

impl Evidence {
    /// What speaks against the pairing, or nothing while that is open.
    pub fn objections(
        &self,
        groups: &Result<Option<CaptureGroups>, OtherCapture>,
        camera_ids: &[String],
    ) -> Option<Vec<String>> {
        match groups {
            Ok(Some(groups)) if !groups.numbers().is_empty() => {
                self.pairing.objections(groups, camera_ids)
            }
            Ok(_) => Some(self.pairing.contradiction(camera_ids).into_iter().collect()),
            Err(other) => Some(vec![format!(
                "Frame Trigger correspondence could not be judged: {other}"
            )]),
        }
    }

    /// A proof can only be refuted, so what is open here was never proven.
    pub fn objections_after_handoff(&self, claim: &Claim, camera_ids: &[String]) -> Vec<String> {
        let mut objections = claim.objections.clone();
        if objections.is_empty() {
            let now = self.objections(&claim.whole_groups, camera_ids);
            objections = now.unwrap_or_else(|| vec![self.pairing.never_proven()]);
        } else if let Some(reason) = self.pairing.contradiction(camera_ids)
            && !objections.contains(&reason)
            && self
                .objections(&claim.whole_groups, camera_ids)
                .is_some_and(|now| now.contains(&reason))
        {
            // Keep the original reasons. Missing frames at the stop only
            // contradict segments that were not already compared.
            objections.push(reason);
        }
        objections
    }

    /// Judges a segment as it stands now.
    pub fn judge(&self, claim: &Claim, camera_ids: &[String]) -> SegmentOutcome {
        let objections = self.objections_after_handoff(claim, camera_ids);
        let mut losses = claim.losses.clone();
        // A frame that was kept is listed with its position.
        let unlisted = self.frame_faults.iter().filter(|fault| {
            fault.group < claim.end_group && !claim.kept[fault.camera].contains(&fault.group)
        });
        losses.extend(unlisted.map(|fault| Loss::Integrity(fault.to_fault(camera_ids))));
        let faults = self.faults.iter();
        let concerns = faults.filter(|fault| fault.first_group < claim.end_group);
        losses.extend(concerns.map(|fault| Loss::Integrity(fault.fault.clone())));
        losses.extend(objections.into_iter().map(Loss::Correspondence));
        match &claim.ended {
            None => SegmentOutcome::of_full_window(losses),
            Some(cause) => {
                let cause = cause.clone();
                losses.push(Loss::CaptureEnded {
                    cause: cause.clone(),
                });
                SegmentOutcome::Incomplete { cause, losses }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AcquisitionStart, Frame, Group, acquisition::Acquisition};
    use cam_recorder_events::{DeviceNanos, HostNanos};
    use cam_recorder_model::SegmentWindow;
    use cam_recorder_timing::{
        BoundaryReading, CameraDeliveries, CameraTiming, CaptureId, FrameRate, QuietBoundary,
    };

    /// A segment is only handed over without objections if it was proven, and a proof
    /// is never open again. If it were, the segment must not stay valid.
    #[test]
    fn a_segment_without_objections_and_without_a_proof_is_invalid() {
        let capture = CaptureId(1);
        let reading = BoundaryReading {
            capture,
            pulse_count: 0,
            cameras: vec![CameraDeliveries {
                received: 0,
                queued: 0,
            }],
        };
        let start = AcquisitionStart {
            capture,
            window: SegmentWindow::new(0, 1).unwrap(),
            frame_rate: FrameRate::from_hz(50.0).unwrap(),
            cameras: vec![CameraTiming::new(4000.0, 4000.0).unwrap()],
            baseline: QuietBoundary::settled(&reading, reading.clone()).unwrap(),
            baseline_read: HostNanos(0),
        };
        let ids = ["cam-red".to_owned()];
        let mut acquisition = Acquisition::new(1, start).unwrap();
        let first = acquisition.evidence.pairing.first_recordable_group();
        let groups = (0..=first).map(|number| {
            let ended_ns = number * 20_000_000 + 8_000_000;
            let frame = Frame {
                frame_id: number,
                timestamp_ns: Some(DeviceNanos(ended_ns)),
                received_ns: HostNanos(ended_ns),
                image: (),
            };
            let frames = vec![Some(Ok(frame))];
            acquisition
                .assess(&Group { capture, frames }, &ids)
                .unwrap()
        });
        let (group, findings) = groups.last().unwrap();
        assert!(findings.is_none());
        let kept = first..first + 1;
        let claim = Claim {
            whole_groups: Ok(Some(group)),
            kept: vec![kept],
            end_group: first + 1,
            losses: Vec::new(),
            ended: None,
            objections: Vec::new(),
        };
        let outcome = acquisition.evidence.judge(&claim, &ids);
        assert!(matches!(outcome, SegmentOutcome::Invalid { .. }));
    }
}
