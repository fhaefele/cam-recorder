//! Evidence that the frames of several cameras belong to the same Frame
//! Trigger.

mod applied;
mod cadence;

pub use applied::{CameraTiming, FrameRate, InvalidTiming, TransferOffsets, capture_deadline};
pub use cadence::{CadenceStatistics, CameraCadence};
