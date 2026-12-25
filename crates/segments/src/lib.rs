//! Which frames belong to a Recording Segment, and what can be said about them.
//!
//! [`Selector`] is the only owner of the recording state. It takes camera
//! groups, Recording Trigger Requests and faults, and gives away finished
//! [`Segment`]s. It has no threads, reads no clock and performs no I/O, so every
//! order of events can be tested. Times are arguments.
//!
//! # Windows
//!
//! With `P` pre-trigger and `Q` post-trigger frames, every camera of a complete
//! segment has `P + Q` frames:
//!
//! ```text
//! position 0 .. P      the last P groups before the request was committed
//! position P           the Trigger Frame, the first group after the boundary
//! position P .. P + Q  the post-trigger window
//! ```
//!
//! The boundary is the last complete group that was observed before the commit.
//! What is still queued in the driver must be observed first.
//!
//! # Pairing
//!
//! Whether the frames of a group belong to the same Frame Trigger is often
//! known only one group later. A segment therefore stays here until all its
//! groups are confirmed ([`Selector::confirm_groups`]), a fault says where the
//! trustworthy groups end ([`Selector::fault`]), or the acquisition ends with a
//! pulse audit ([`Selector::end_acquisition`]). Without any of them it is never
//! valid.
//!
//! # Images
//!
//! An image is a handle of any type. The selector moves handles and never
//! clones them, so dropping one is its release. Handles leave the selector
//! inside a [`Segment`] or are dropped as soon as no segment can need them.

mod accounting;
mod acquisition;
mod capture;
mod fault;
mod group;
mod pairing;
mod refusal;
mod rejection;
mod request;
mod segment;
mod selector;

pub use accounting::{CameraAccounting, Loss};
pub use fault::{AfterFault, Extent};
pub use group::{Boundary, Delivery, Frame, Group, InvalidGroup, LossKind, LostFrame, Windows};
pub use pairing::Audit;
pub use refusal::{NoAcknowledgementExpected, NotReady, NotRecording, RestartRefused};
pub use rejection::{MAX_REJECTION_ROWS, MAX_REJECTION_TEXT_BYTES, Rejection, Rejections};
pub use request::{Admission, Commitment, Obstacle, Route, Ticket, TriggerRequest};
pub use segment::{
    Acknowledgement, CameraFrames, OutputSwitch, Segment, SegmentOutcome, TriggerEvidence,
};
pub use selector::{Handoff, Observed, Selector, Slot, State, Waiting};
