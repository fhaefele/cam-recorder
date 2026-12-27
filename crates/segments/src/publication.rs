use crate::{Segment, SegmentOutcome, claim::Claim};
use cam_recorder_events::SegmentRef;
use std::{
    fmt,
    hash::{Hash, Hasher},
    sync::Weak,
};

/// A segment whose capture ended and that was not handed over yet, see
/// [`Selector::captured`](crate::Selector::captured).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedSegment<'a> {
    pub recording_number: u64,
    pub identity: &'a SegmentRef,
    /// The number of images of each camera, in the order given to the selector.
    pub images: Vec<u64>,
    /// Whether every camera has a frame for each position of the window.
    pub is_full: bool,
    /// Whether something speaks against the segment already. Otherwise it is proven or
    /// waits for its proof.
    pub is_refuted: bool,
}

/// Names one segment that was handed over. No other one has the same, also not one with the
/// same number in another session, and only the selector makes it.
///
/// It holds no image, so a writer can keep it after the [`Segment`] is dropped and compare
/// it with that of the [`Clearance`].
#[derive(Clone, Debug)]
pub struct HandoffId(
    /// Dead once the segment is dropped. Its address is not used again before that of the last
    /// copy.
    pub(crate) Weak<()>,
);

impl PartialEq for HandoffId {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

impl Eq for HandoffId {}

impl Hash for HandoffId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Like Weak::ptr_eq, this still identifies the allocation after the
        // writer has dropped the segment and its images.
        self.0.as_ptr().hash(state);
    }
}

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
    pub(crate) id: HandoffId,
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
/// so the question cannot be forgotten. It counts only for the segment with the same
/// [`HandoffId`], because the numbers of recordings begin anew in every session.
///
/// Use it at once, because it says what was known when it was given.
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

    /// The segment that this permits to publish. Publish no other one.
    pub const fn handoff_id(&self) -> &HandoffId {
        &self.slot.id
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
    /// The slot is not one of this selector.
    Unknown(Slot),
    /// The outcome is another one now. Store it and ask again.
    Changed { slot: Slot, outcome: SegmentOutcome },
}

impl fmt::Display for NotCleared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unknown(_) => NOT_HANDED_OVER,
            Self::Changed { .. } => "the outcome of the recording changed while it was written",
        })
    }
}

impl std::error::Error for NotCleared {}

/// Why a slot did not become free.
#[derive(Debug, PartialEq)]
pub enum NotReleased<T> {
    /// The [`Segment`] with its images still exists. Drop it and try again.
    StillHeld(T),
    /// The slot is not one of this selector, so trying again does not help.
    Unknown(T),
}

impl<T> fmt::Display for NotReleased<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::StillHeld(_) => "the images of the recording are still in use",
            Self::Unknown(_) => NOT_HANDED_OVER,
        })
    }
}

impl<T: fmt::Debug> std::error::Error for NotReleased<T> {}

const NOT_HANDED_OVER: &str = "the recording was not handed over by this session";

/// A segment whose slot is held outside.
pub(crate) struct Outstanding {
    pub id: HandoffId,
    pub standing: Standing,
}

pub(crate) enum Standing {
    /// Depends on the evidence of the current acquisition.
    Current(Claim),
    /// The acquisition is over, so nothing can change any more.
    Settled(SegmentOutcome),
}
