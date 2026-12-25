use crate::{AuditDecision, PairingMonitor};

/// Whether the groups of a recorded segment are known to be paired correctly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum SegmentProof {
    /// The segment may be published as valid, as far as pairing is concerned.
    Proven,
    /// Neither confirmed nor refuted. Wait for the next group or for the audit
    /// at the stop. If neither comes, the segment is not valid.
    Open,
    /// The segment must not be published as valid.
    Refuted,
}

/// Decides about a segment whose last group has the index `last_group` in
/// `pairing`. `audit` is the comparison at the stop, if it has taken place.
///
/// - A fault inside the segment refutes it.
/// - A mismatch between pulses and frames refutes it, unless the monitor
///   explains the mismatch by a fault after a segment it had confirmed.
/// - Confirmed groups prove it without waiting for the stop.
/// - An agreeing audit proves groups that no later group could confirm.
pub fn judge_segment(
    last_group: u64,
    pairing: &PairingMonitor,
    audit: Option<&AuditDecision>,
) -> SegmentProof {
    let confirmed = pairing.confirmed().contains(&last_group);
    match (pairing.fault(), audit) {
        (Some(fault), _) if last_group >= fault.first_group() => SegmentProof::Refuted,
        (None, Some(AuditDecision::Mismatch { .. })) => SegmentProof::Refuted,
        _ if confirmed => SegmentProof::Proven,
        (_, Some(AuditDecision::Agreed { .. })) => SegmentProof::Proven,
        _ => SegmentProof::Open,
    }
}
