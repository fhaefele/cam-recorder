use crate::{Segment, SegmentOutcome, claim::Claim};
use std::{fmt, sync::Weak};

/// A segment for the writer.
#[derive(Debug)]
pub struct Handoff<H> {
    pub slot: Slot,
    pub segment: Segment<H>,
    /// What is known at this moment. The writer can store it, but only
    /// [`Selector::clear_for_publication`](crate::Selector::clear_for_publication)
    /// tells whether it still holds.
    pub provisional_outcome: SegmentOutcome,
}

/// The recording slot of a segment that left the selector. It becomes free with
/// [`Selector::release`](crate::Selector::release) after the publication, or with
/// [`Selector::abandon`](crate::Selector::abandon). Keep it away from code that
/// can fail, because a lost slot is never free again.
#[derive(Debug, PartialEq, Eq)]
#[must_use = "a lost slot reduces the recording capacity"]
pub struct Slot {
    pub(crate) recording_number: u64,
}

impl Slot {
    pub const fn recording_number(&self) -> u64 {
        self.recording_number
    }
}

/// The permission to publish a segment with this outcome.
///
/// Code that gives a recording its final name should demand a clearance. There
/// is no other source of one than
/// [`Selector::clear_for_publication`](crate::Selector::clear_for_publication),
/// so the question cannot be forgotten. Use it at once, because it says what was
/// known when it was given.
#[derive(Debug)]
#[must_use = "it holds the slot of the segment"]
pub struct Clearance {
    pub(crate) slot: Slot,
    pub(crate) outcome: SegmentOutcome,
}

impl Clearance {
    pub const fn recording_number(&self) -> u64 {
        self.slot.recording_number
    }

    /// The outcome of the segment for the session log and the summary.
    pub const fn outcome(&self) -> &SegmentOutcome {
        &self.outcome
    }

    /// Gives up the clearance, to ask again or to abandon the segment.
    pub fn into_slot(self) -> Slot {
        self.slot
    }
}

/// Why a segment must not be published now.
#[derive(Debug, PartialEq)]
pub enum NotCleared {
    /// The pairing of its groups is in doubt again. Ask again after the next
    /// group or the end of the acquisition.
    Undecided(Slot),
    /// The outcome is another one now. Store it and ask again.
    Changed { slot: Slot, outcome: SegmentOutcome },
}

impl fmt::Display for NotCleared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Undecided(_) => "the outcome of the recording is not known yet",
            Self::Changed { .. } => "the outcome of the recording changed while it was written",
        })
    }
}

impl std::error::Error for NotCleared {}

/// The slot cannot be free yet, because the [`Segment`] with its images still
/// exists.
#[derive(Debug)]
pub struct StillHeld<T>(pub T);

impl<T> fmt::Display for StillHeld<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the images of the recording are still in use")
    }
}

impl<T: fmt::Debug> std::error::Error for StillHeld<T> {}

/// A segment whose slot is held outside.
pub(crate) struct Outstanding {
    pub recording_number: u64,
    pub standing: Standing,
    /// Dead once the segment is dropped.
    pub in_use: Weak<()>,
}

pub(crate) enum Standing {
    /// Depends on the evidence of the current acquisition.
    Current(Claim),
    /// The acquisition is over, so nothing can change any more.
    Settled(SegmentOutcome),
}
