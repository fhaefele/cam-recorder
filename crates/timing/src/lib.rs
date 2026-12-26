//! Evidence that the frames of several cameras belong to the same Frame
//! Trigger.
//!
//! A camera can skip a pulse while the numbers of its delivered frames stay
//! consecutive, so equal numbers prove nothing. This crate judges the transfer
//! timestamps while capturing ([`PairingMonitor`]) and compares generated
//! pulses with delivered frames once the pulses are stopped ([`PulseAudit`]).
//! [`judge_segment`] combines both and is the only place that decides whether the
//! pairing of a recording may be called valid.
//!
//! Cameras are identified by their position in the camera group. Nothing here
//! performs I/O or reads a clock. All evidence concerns transfers and does not
//! prove when a sensor was exposed.

mod applied;
mod cadence;
mod pairing;
mod pulses;
mod segment;
mod transport;

pub use applied::{CameraTiming, FrameRate, InvalidTiming, TransferOffsets, capture_deadline};
pub use cadence::{CadenceStatistics, CameraCadence};
pub use pairing::{
    Delivery, FrameEvidence, GroupEvidence, GroupStatus, LateFrame, MissingFrames, PairingFault,
    PairingFaultCause, PairingMonitor,
};
pub use pulses::{
    AuditDecision, BoundaryReading, CameraDeliveries, FrameMismatch, Inconclusive, PulseAudit,
    PulseCountError, QuietBoundary, Unsettled,
};
pub use segment::{InvalidSegment, SegmentProof, judge_segment};
pub use transport::{
    CounterIncrease, CounterReading, CounterSample, EventCount, PulseRole, TransportCounter,
    TransportFault, TransportMonitor, TransportReport, Unobservable, UnobservableReason,
    connector_reading,
};
