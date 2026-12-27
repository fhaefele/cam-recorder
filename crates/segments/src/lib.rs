//! Which frames belong to a Recording Segment, and what can be said about them.
//!
//! [`Selector`] is the only owner of the recording state. It takes camera
//! groups, Recording Trigger Requests and faults, and gives away finished
//! [`Segment`]s. It has no threads, reads no clock and performs no I/O, so every
//! order of events can be tested. Times are arguments, and all of them come from the
//! monotonic clock of the host.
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
//! The selector judges every group with the pairing check of
//! `cam-recorder-timing`. Its first groups after a start only settle, so they
//! are never part of a segment and requests are refused until they are over.
//!
//! The timestamps of the frames only show faults. A group is proven by the readings
//! of the pulse counter while pulses run, or by the counts after they stopped. A
//! finished segment waits here until all its groups are proven or refuted. That
//! takes one recording slot. So if nothing proves it in time while the session
//! records, it is handed over as invalid.
//!
//! Every frame that was received is counted, also after a fault, because the
//! numbers of pulses and frames can refute or prove what the timestamps say. If they
//! contradict each other, the call that finds it returns a fault. No segment that this
//! refutes leaves as valid from then on, whether it is captured, waits or is written.
//! All groups and readings have to be passed on before the counts of the end.
//!
//! A single count that cannot be true changes nothing. If the counter is lost for good,
//! that is a fault as well, because nothing would prove the segments that follow.
//!
//! Every group and every reading of a counter names the start of the pulses that it
//! belongs to. Those of another start are refused and change nothing. A group keeps
//! the name that it gets on arrival until its segment is judged.
//!
//! # Outcome
//!
//! Even a proven segment can be refuted later, while it is being written, but an
//! invalid one never becomes valid. A [`Handoff`] therefore has only a provisional
//! outcome. [`Selector::clear_for_publication`] asks again and is the only source of
//! the [`Clearance`] that a publication should demand.
//!
//! - *Valid*: every camera has an image at every position, all groups are
//!   proven, and there is no loss and no fault.
//! - *Invalid*: the window is full, but something speaks against it.
//! - *Incomplete*: the window is not full.
//!
//! An image whose time is unknown or not after the one before cannot be paired. It
//! is always reported and ends the window, also without recovery.
//!
//! After the first gap or lost frame without a time, nobody can tell whether later
//! frames belong together. A segment that contains them says so in its losses,
//! next to the lost frames.
//!
//! # Images
//!
//! An image is a handle of any type. The selector moves handles and never
//! clones them, so dropping one is its release. Handles leave the selector
//! inside a [`Segment`] or are dropped as soon as no segment can need them.
//!
//! With a recording capacity of `C`, the selector and the segments that it handed
//! over never hold more than `C * (P + Q) + P` groups: one window per slot and the
//! history for the next one. A group that waits for its proof is part of either,
//! so waiting needs no room of its own. A slot can only be freed after the
//! [`Segment`] with its images was dropped.

mod accounting;
mod acquisition;
mod capture;
mod claim;
mod fault;
mod group;
mod pairing;
mod publication;
mod refusal;
mod rejection;
mod request;
mod segment;
mod selector;

pub use accounting::{CameraAccounting, Loss};
pub use acquisition::{AcquisitionStart, NoFinalCounts};
pub use fault::AfterFault;
pub use group::{Boundary, Damage, DamageKind, FailedFrame, Frame, Group, Received};
pub use publication::{
    CapturedSegment, Clearance, Handoff, HandoffId, NotCleared, NotReleased, Slot,
};
pub use refusal::{
    EndRefused, NoAcknowledgementExpected, NotReady, NotRecording, RestartRefused, StartRefused,
};
pub use rejection::{MAX_REJECTION_ROWS, MAX_REJECTION_TEXT_BYTES, Rejection, Rejections};
pub use request::{Admission, Commitment, Obstacle, Route, Ticket, TriggerRequest, UnknownTicket};
pub use segment::{
    Acknowledgement, CameraFrames, OutputSwitch, Segment, SegmentOutcome, TriggerEvidence,
};
pub use selector::{Observed, Selector, State, Waiting};
