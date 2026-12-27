//! What the commands report: outcomes, session events, the session log and
//! output that never disturbs the work it describes.
//!
//! - [`Outcome`] is the result of every command, with its exit code.
//! - [`Event`] is one thing that happened in a recording session. The same JSON
//!   goes to `runtime.jsonl` and to a client of `record --json`.
//! - [`SessionLog`] writes `runtime.jsonl` on its own thread, and
//!   [`LogReader`] reads it.
//! - [`RecordStatus`] shows a running recording on stdout, and
//!   [`deliver_report`] prints the result of every other command.
//!
//! # Units and clocks
//!
//! A JSON key names its unit: `_ns` nanoseconds, `_ms` milliseconds, `_seconds`
//! seconds, `_hz` hertz and `_bytes` bytes. Rust fields carry the same names.
//! [`HostNanos`] is a time of the host's monotonic clock and [`DeviceNanos`] one
//! of a camera or frame grabber. The two have different origins, so the types
//! keep them from being compared.
#![deny(clippy::print_stdout, clippy::print_stderr)]

mod camera_output;
mod clock;
mod diagnostic;
mod event;
mod json;
mod log;
mod outcome;
mod queue;
mod report;
mod status;
mod style;

pub use camera_output::camera_output;
pub use clock::{DeviceNanos, HostNanos};
pub use diagnostic::{Diagnostic, Scalar};
pub use event::*;
pub use json::document as json_document;
pub use log::{
    Conflict, Decoded, Entry, LineProblem, LogFailure, LogReader, LogReport, LogStorage,
    ReadLimits, Record, RecordingResult, SessionEnd, SessionLog, UnknownEnd, incomplete_path,
    recording_name,
};
pub use outcome::{Failure, Outcome, Severity, error_text};
pub use report::{deliver_failure, deliver_report, write as write_text};
pub use status::{EventRenderer, RecordStatus, StatusStream, StatusTarget, usage_error_event};
pub use style::{ColorChoice, Role, Style, one_line};
