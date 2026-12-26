use crate::{Loss, SegmentOutcome, accounting::is_listed, acquisition::Evidence, pairing::Proof};
use std::ops::Range;

/// What a segment itself says about its outcome. The rest is the evidence of its
/// acquisition, which can still grow.
#[derive(Debug)]
pub(crate) struct Claim {
    /// The groups whose pairing has to be proven.
    pub whole_groups: Range<u64>,
    /// The group after the last one that was observed for the segment.
    pub end_group: u64,
    /// Damaged and missing frames, and a failed acknowledgement.
    pub losses: Vec<Loss>,
    /// Why the window is not full.
    pub ended: Option<String>,
}

impl Evidence {
    /// Judges a segment as it stands now, or returns nothing while that is open.
    pub fn judge(&self, claim: &Claim, camera_ids: &[String]) -> Option<SegmentOutcome> {
        let proof = self.proof(claim.whole_groups.clone(), camera_ids)?;
        Some(self.outcome(claim, proof))
    }

    pub fn proof(&self, groups: Range<u64>, camera_ids: &[String]) -> Option<Proof> {
        if groups.is_empty() {
            // A fault took these groups away.
            return Some(Proof::Proven);
        }
        self.pairing.proof(groups, camera_ids)
    }

    pub fn outcome(&self, claim: &Claim, proof: Proof) -> SegmentOutcome {
        let mut losses = claim.losses.clone();
        let concerns = self.faults.iter().filter(|fault| {
            fault.first_group < claim.end_group && !is_listed(&fault.fault, &claim.losses)
        });
        losses.extend(concerns.map(|fault| Loss::Integrity(fault.fault.clone())));
        match proof {
            Proof::Proven => {}
            // The fault or its frames are listed. This only makes sure of it.
            Proof::Faulty if !losses.is_empty() => {}
            Proof::Faulty => losses.push(Loss::Correspondence(
                "Frame Trigger correspondence is refuted".into(),
            )),
            Proof::Unproven(objection) => losses.push(Loss::Correspondence(objection)),
        }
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
