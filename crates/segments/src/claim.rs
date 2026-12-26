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
}

impl Evidence {
    /// Judges a segment as it stands now, or returns nothing while that is open.
    pub fn judge(&self, claim: &Claim, camera_ids: &[String]) -> Option<SegmentOutcome> {
        let objections = self.objections(&claim.whole_groups, camera_ids)?;
        Some(self.outcome(claim, objections, camera_ids))
    }

    /// What speaks against the pairing, or nothing while that is open.
    pub fn objections(
        &self,
        groups: &Result<Option<CaptureGroups>, OtherCapture>,
        camera_ids: &[String],
    ) -> Option<Vec<String>> {
        match groups {
            Ok(groups) => self.pairing.objections(groups.as_ref(), camera_ids),
            Err(other) => Some(vec![format!(
                "Frame Trigger correspondence could not be judged: {other}"
            )]),
        }
    }

    /// `objections` speak against the pairing.
    pub fn outcome(
        &self,
        claim: &Claim,
        objections: Vec<String>,
        camera_ids: &[String],
    ) -> SegmentOutcome {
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
