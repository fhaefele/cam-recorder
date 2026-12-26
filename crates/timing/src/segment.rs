use std::{fmt, ops::Range};

use crate::{AuditDecision, PairingMonitor};

/// What is known now about the pairing of a recorded segment.
///
/// The answer can change. The comparison at the stop may refute a segment that
/// its timestamps had proven, so ask again immediately before publishing. The
/// verdict is final only for a segment that has been published.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum SegmentProof {
    /// Nothing speaks against publishing the segment as valid at this moment.
    Proven,
    /// Neither proven nor refuted. Wait for the next group or for the audit at
    /// the stop. If neither comes, the segment is not valid.
    Open,
    /// The segment must not be published as valid.
    Refuted,
}

/// The groups cannot be those of a segment, so there is nothing to judge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidSegment {
    Empty,
    /// The segment contains groups from before the expected time was known.
    Settling,
    /// The monitor has not seen all groups of the segment.
    NotReceived,
}

impl fmt::Display for InvalidSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "the segment has no groups",
            Self::Settling => "the segment contains groups that were received while settling",
            Self::NotReceived => "the segment contains groups that were not received",
        })
    }
}

impl std::error::Error for InvalidSegment {}

/// Decides about the segment with these groups of `pairing`, counted from the
/// start of the pulses. `audit` is the comparison of the same run, if it has
/// taken place.
///
/// - A fault inside the segment or before it refutes it.
/// - A mismatch that contradicts the monitor refutes it, even if its groups are
///   confirmed. See [`AuditDecision::is_integrity_fault`] for what contradicts.
/// - An audit that agrees about the whole run proves all other groups.
/// - Confirmed groups are proven, unless a later fault
///   [takes their proof away](crate::PairingFault::keeps_confirmed).
///
/// A mismatch that contradicts the monitor is an integrity fault of its own. It
/// also casts doubt on segments of this run that are already published.
pub fn judge_segment(
    groups: Range<u64>,
    pairing: &PairingMonitor,
    audit: Option<&AuditDecision>,
) -> Result<SegmentProof, InvalidSegment> {
    if groups.is_empty() {
        return Err(InvalidSegment::Empty);
    }
    if groups.start < pairing.confirmed().start {
        return Err(InvalidSegment::Settling);
    }
    let fault = pairing.fault();
    if fault.is_some_and(|fault| groups.end > fault.first_group()) {
        return Ok(SegmentProof::Refuted);
    }
    if groups.end > pairing.received_groups() {
        return Err(InvalidSegment::NotReceived);
    }
    if audit.is_some_and(|audit| audit.is_integrity_fault(fault)) {
        return Ok(SegmentProof::Refuted);
    }
    // The monitor stops counting at a fault, but pulses and frames go on.
    let agreed = audit.is_some_and(|audit| {
        matches!(*audit, AuditDecision::Agreed { pulses, cameras }
            if cameras == pairing.camera_count()
                && (pulses == pairing.received_groups()
                    || fault.is_some() && pulses > pairing.received_groups()))
    });
    let confirmed =
        groups.end <= pairing.confirmed().end && fault.is_none_or(|fault| fault.keeps_confirmed);
    Ok(if agreed || confirmed {
        SegmentProof::Proven
    } else {
        SegmentProof::Open
    })
}
