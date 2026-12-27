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
//!
//! # What a recorder has to write
//!
//! A session is a success only if its events prove it, see [`SessionEnd`]. The
//! threads of a recorder can write side by side, and the order of their events
//! does not matter except for these rules. A session that breaks one of them
//! contradicts itself or is not proven, although its recordings may be good.
//!
//! The session:
//!
//! 1. `session-start` is the first event and `shutdown-complete` the last, after
//!    all threads have written theirs. Its summary counts every request once.
//! 2. Every event has the `acquisition_index` and the `configuration_revision`
//!    that the lines before it lead to, not those of the moment at which
//!    something happened. Only an event about a recording keeps the
//!    `configuration_revision` and the `capture_acquisition_index` of its
//!    request, and a rejected request can have older settings.
//! 3. `startup` comes before the first request of an acquisition. After a recovery
//!    it has the same cameras and the same window, unless `configuration-applied`
//!    changed the window before.
//! 4. `configuration-applied` comes while the cameras run, after the accepted
//!    requests with the old settings and before those with the new ones.
//! 5. If any camera was opened, `acquisition-stopped` comes before the end, and
//!    after `front-gpio-startup`, `camera-timing` and `integrity-counters` of its
//!    acquisition.
//!
//! A recording:
//!
//! 6. The accepted `request` is its first event. It comes before the Frame
//!    Triggers stop. All recordings are in one directory that is always spelled
//!    the same, each with an `.h5` name of its own.
//! 7. `acknowledgement` command-issued and completed, `capture-complete`, the
//!    segment summary and `writer-start` come once each, in any order, before
//!    `writer-complete`. The verdict of `writer-complete` is that of the summary.
//! 8. A capture that was cut off has neither `capture-complete` nor a summary. Its
//!    result is `segment-incomplete`, with the path of the `.incomplete.h5` file.
//! 9. `acknowledgement` completed comes for every request, also after low-failed
//!    and if the capture was cut off, and before any result.
//! 10. There is one result, and it is final. A writer that tries again reports
//!     `writer-failure` only when it gives up. Only `capacity-released`,
//!     `publication-continuity` and `publication-drained` can follow.
//! 11. If a named fault or a low-failed `acknowledgement` speaks against a
//!     recording, its summary is not valid, whichever of the two comes first.
//!
//! Faults:
//!
//! 12. A fault without a name, a `frame-loss` observed and an
//!     `acquisition-stopped` with faults make the recording doubtful whose
//!     `capture-complete` is still missing. So `capture-complete` comes before a
//!     fault that happened after the last frame. A fault that spoiled a capture
//!     and is found only after `capture-complete` names the recording.
//! 13. Every fault comes before the `recovery-started` that is for it, and before
//!     the `recovery-restarting` that ends its acquisition.
//! 14. The steps of a recovery come in this order: `recovery-started`,
//!     `acquisition-stopped`, `recovery-acquisition-stopped`,
//!     `recovery-restarting`, `startup`, `recovery-history-ready` and
//!     `recovery-complete`. The next acquisition writes nothing before
//!     `recovery-restarting`. After a new fault, all steps come again.
//! 15. `recovery-cancelled` comes only between `recovery-started` and
//!     `recovery-complete`. If the operator stops the session after a fault and
//!     before its recovery, the session has failed.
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
    ReadLimits, Record, SessionEnd, SessionLog, UnknownEnd,
};
pub use outcome::{Failure, Outcome, Severity, error_text};
pub use report::{deliver_failure, deliver_report, write as write_text};
pub use status::{EventRenderer, RecordStatus, StatusStream, StatusTarget, usage_error_event};
pub use style::{ColorChoice, Role, Style, one_line};
