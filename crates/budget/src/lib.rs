//! Memory and disk space that a recording session needs.
//!
//! [`Budget`] estimates both from the settings alone, before anything is
//! allocated. [`Available`] holds what the machine has, and
//! [`Budget::require`] refuses a session that does not fit. This is an upper
//! bound for sessions with up to `recording_capacity` unfinished segments, not
//! for all recordings of a session.
//!
//! A changed image size needs another pool. [`Available::measure_as_if_freed`]
//! answers whether it would fit while the cameras still run, and
//! [`replace_pool`] makes the change after they have stopped.

mod available;
mod estimate;
mod limits;

pub use available::{
    Available, MeasureError, ReplaceError, System, ThisMachine, file_size_limit, replace_pool,
};
pub use estimate::{
    Budget, CannotRecord, EstimateTooLarge, PoolTooLarge, Shortage, slot_layout,
    unknown_buffer_counts,
};
pub use limits::{address_space, require_free_tasks};
