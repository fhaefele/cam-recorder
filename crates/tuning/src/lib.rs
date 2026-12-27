//! Camera Tuning: one browser tab changes camera settings while a session runs.
//!
//! Nothing here opens a camera or a file, starts a thread or reads a clock.
//!
//! - [`Tuning`] knows who is in control, what state the cameras are in, and whether a
//!   recording may start. The thread that owns the cameras holds it, gives it the
//!   commands of the browser and does what it asks for.
//! - [`check_draft`], [`check_exposure`] and [`check_rate`] say which settings fit, with
//!   an error for each field and suggestions that help.
//! - [`nearest_region`], [`smaller_region`], [`to_upright`] and [`from_upright`] calculate
//!   readout regions.
//!
//! # The way of a change
//!
//! ```text
//! Locked -> Draining -> Unlocked -> Applying -> Unlocked -> Locking -> Locked
//!    recording is possible only here, at both ends
//! ```
//!
//! An Apply stops the cameras, writes the settings and reads them back. If every camera
//! confirms them and can deliver the frame rate, they become the next revision. If not,
//! the cameras get the settings of the current revision again, which are read back as
//! well. In both cases recording stays locked out until the operator locks the settings
//! and the history before a trigger holds only new images.

mod action;
mod apply;
mod command;
mod control;
mod field;
mod limits;
mod rate;
mod receipts;
mod region;
mod status;

pub use action::{
    Action, CameraAction, CameraActionId, CameraTask, Committed, LastingAction, LastingActionId,
    LastingTask, RecoveryId, Revision,
};
pub use apply::{
    ApplyReport, ApplyResult, CameraOutcome, CameraReport, NotStarted, Rejected, Trial,
    TriggerReadback, judge,
};
pub use command::{Accepted, Command, Handled, Lease, Refusal, RefusalReason, Request};
pub use control::Tuning;
pub use field::{CameraField, Field, UnknownField, changes};
pub use limits::{CameraRanges, FieldError, Limits, Problem, SettingRange, check_draft};
pub use rate::{CameraSpeed, Conflict, Suggestion, SuggestionKind, check_exposure, check_rate};
pub use region::{from_upright, nearest_region, smaller_region, to_upright};
pub use status::{CameraState, Operation, OperationState, Phase, Status};
