//! Evidence that the frames of several cameras belong to the same Frame
//! Trigger.
//!
//! A camera can skip a pulse while the numbers of its delivered frames stay
//! consecutive, so equal numbers prove nothing. This crate judges the transfer
//! timestamps while capturing ([`PairingMonitor`]) and compares generated pulses with
//! delivered frames, while capturing and once more after the pulses are stopped
//! ([`AuditDecision`]).
//! [`PulseRun`] combines both for one start of the pulses and is the only place
//! that decides whether the pairing of a recording may be called valid.
//!
//! Cameras are identified by their position in the camera group. Nothing here
//! performs I/O or reads a clock. All evidence concerns transfers and does not
//! prove when a sensor was exposed.

mod applied;
mod cadence;
mod capture;
mod comparison;
mod pairing;
mod pulses;
mod run;
mod transport;

pub use applied::{CameraTiming, FrameRate, InvalidTiming, TransferOffsets, capture_deadline};
pub use cadence::{CadenceStatistics, CameraCadence};
pub use capture::{CaptureGroups, CaptureId, OtherCapture, Refused};
pub use pairing::{
    Delivery, FrameEvidence, GroupEvidence, GroupStatus, LateFrame, MissingFrames, PairingFault,
    PairingFaultCause, PairingMonitor,
};
pub use pulses::{
    AuditDecision, BoundaryReading, CameraDeliveries, FrameMismatch, Inconclusive, PulseCountError,
    QuietBoundary, Unsettled, UnsettledReason,
};
pub use run::{
    InvalidSegment, PulseReading, PulseRun, ReceivedGroup, SegmentProof, StoppedRun, WrongBoundary,
};
pub use transport::{
    CounterIncrease, CounterReading, CounterSample, EventCount, PulseRole, TransportCounter,
    TransportFault, TransportMonitor, TransportReport, Unobservable, UnobservableReason,
    connector_reading,
};
