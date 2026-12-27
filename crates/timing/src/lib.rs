//! Evidence that the frames of several cameras belong to the same Frame
//! Trigger.
//!
//! A camera can skip a pulse while the numbers of its delivered frames stay
//! consecutive, so equal numbers prove nothing. [`PulseRun`] judges the transfer
//! timestamps of one start of the pulses and compares the generated pulses with the
//! delivered frames, while capturing and once more after the pulses are stopped. It is
//! the only place that decides whether the pairing of a recording may be called valid.
//!
//! Cameras are identified by their position in the camera group. Nothing here
//! performs I/O or reads a clock. All evidence concerns transfers and does not
//! prove when a sensor was exposed.

mod applied;
mod cadence;
mod capture;
mod comparison;
mod contradiction;
mod delays;
mod pace;
mod pairing;
mod pulses;
mod run;
mod tolerances;
mod transport;

pub use applied::{CameraTiming, FrameRate, InvalidTiming, capture_deadline};
pub use cadence::{CadenceStatistics, CameraCadence, TRANSFER_CLOCK};
pub use capture::{CaptureGroups, CaptureId, OtherCapture, Refused};
pub use contradiction::Contradiction;
pub use pairing::{
    Delivery, FrameEvidence, GroupEvidence, GroupStatus, LateFrame, PairingFault, PairingFaultCause,
};
pub use pulses::{
    AuditDecision, BoundaryReading, CameraDeliveries, FrameMismatch, Inconclusive, PulseCountError,
    QuietBoundary, Unsettled, UnsettledReason,
};
pub use run::{
    CountedPulses, InvalidSegment, PulseReading, PulseRun, ReceivedGroup, RunEnd, SegmentProof,
    StoppedRun, WrongBoundary,
};
pub use transport::{
    CounterIncrease, CounterReading, CounterSample, EventCount, PulseRole, TransportCounter,
    TransportFault, TransportMonitor, TransportReport, Unobservable, UnobservableReason,
    connector_reading,
};
