//! What the commands report: outcomes, session events and the session log.
//!
//! - [`Outcome`] is the result of every command, with its exit code.
//! - [`Event`] is one thing that happened in a recording session. The same JSON
//!   goes to `runtime.jsonl` and to a client of `record --json`.
//! - [`SessionLog`] writes `runtime.jsonl` on its own thread, and
//!   [`LogReader`] reads it.
//!
//! # Units and clocks
//!
//! A JSON key names its unit: `_ns` nanoseconds, `_ms` milliseconds, `_seconds`
//! seconds, `_hz` hertz and `_bytes` bytes. Rust fields carry the same names.
//! [`HostNanos`] is a time of the host's monotonic clock and [`DeviceNanos`] one
//! of a camera or frame grabber. The two have different origins, so the types
//! keep them from being compared.
#![deny(clippy::print_stdout, clippy::print_stderr)]

mod clock;
mod diagnostic;
mod event;
mod json;
mod log;
mod outcome;
mod queue;

pub use clock::{DeviceNanos, HostNanos};
pub use diagnostic::{Diagnostic, Scalar};
pub use event::*;
pub use log::{
    Decoded, Entry, LineProblem, LogFailure, LogReader, LogReport, LogStorage, ReadLimits, Record,
    SessionEnd, SessionLog, UnknownEnd,
};
pub use outcome::{Failure, Outcome, Severity};
