//! Evidence that the frames of several cameras belong to the same Frame
//! Trigger.

mod applied;
mod cadence;
mod pulses;

pub use applied::{CameraTiming, FrameRate, InvalidTiming, TransferOffsets, capture_deadline};
pub use cadence::{CadenceStatistics, CameraCadence};
pub use pulses::{
    AuditDecision, BoundaryReading, CameraDeliveries, FrameMismatch, Inconclusive, PulseAudit,
    PulseCountError, QuietBoundary, Unsettled,
};
