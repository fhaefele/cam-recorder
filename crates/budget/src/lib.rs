//! Memory and disk space that a recording session needs.
//!
//! [`Budget`] estimates both from the settings alone, before anything is
//! allocated. [`Available`] holds what the machine has, and
//! [`Budget::require`] refuses a session that does not fit. This is an upper
//! bound for sessions with up to `recording_capacity` unfinished segments, not
//! for all recordings of a session.

mod available;
mod estimate;

pub use available::{Available, MeasureError, System, ThisMachine};
pub use estimate::{Budget, CannotRecord, EstimateTooLarge, Shortage, slot_layout};
