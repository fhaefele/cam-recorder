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
//! But not every broken rule is noticed. Two cases are dangerous:
//!
//! - **If a summary says valid although a frame was lost, and the fault is written
//!   after `capture-complete` without naming the recording, a bad recording is
//!   valid.** A fault after the last frame looks the same. So before the recorder
//!   writes a summary, it has to read the counters once more after the last frame
//!   and settle every fault that it knows by then: either the fault did not touch
//!   the frames of the recording, or the summary is not valid.
//! - If a fault is written before the `acquisition-stopped` of the acquisition
//!   before, and that of its own does not repeat it, a session is a success that
//!   did not recover from its last fault.
//!
//! Others are harmless, for example a `camera-timing` in the wrong acquisition. The
//! test `session_orders.rs` lists them. It has an entry for each rule.
//!
//! The session:
//!
//! 1. `session-start` is the first event and `shutdown-complete` the last. The
//!    summary of the session counts every request once.
//! 2. Every event has the `acquisition_index` and the `configuration_revision`
//!    that the lines before it lead to, not those of the moment at which
//!    something happened. Only an event about a recording keeps the
//!    `configuration_revision` and the `capture_acquisition_index` of its
//!    request, and a rejected request can have settings that were applied before.
//!    So a thread sets both and queues the event in one step, under one lock, and
//!    in the same order for the log and for [`RecordStatus`].
//! 3. `startup` comes before the accepted requests of its acquisition. After a
//!    recovery it has the same cameras and the same window as before.
//!    `hardware-configuration` has exactly the cameras of the settings, which name
//!    each camera once. Every window is one that a `SegmentWindow` can have.
//! 4. With implicit restarts, `configuration-applied` comes after `startup`, and after a recovery also
//!    after `recovery-complete`. It comes after the accepted requests with older
//!    settings and before those with its own, and the revisions rise.
//! 5. `acquisition-stopped` comes if any camera was opened. What needs the cameras
//!    of an acquisition comes before it, and after the `recovery-restarting` that
//!    begins the acquisition: `front-gpio-startup`, `startup`,
//!    `hardware-configuration`, `acknowledgement-startup`, `camera-timing`,
//!    `integrity-counters`, `configuration-applied`, the accepted requests,
//!    `recovery-history-ready`, `recovery-complete` and all faults. It repeats the
//!    faults of its acquisition. A `lifecycle` hardware-ready, armed,
//!    capturing_post, writer_busy or frame-triggers-stopped and an eligible
//!    `trigger-eligibility` also show that a camera was opened. They can follow
//!    `acquisition-stopped` but must stay in their acquisition.
//!
//! A recording:
//!
//! 6. The accepted `request` is its first event. All recordings are in one
//!    directory that is always spelled the same, each with an `.h5` name of its
//!    own.
//! 7. `acknowledgement` command-issued and completed, `capture-complete`, the
//!    segment summary and `writer-start` come once each, in any order, before
//!    `writer-complete`. The verdict of `writer-complete` is that of the summary.
//!    Completed has the time at which the output was low again, which is not 0.
//! 8. A capture that was cut off has neither `capture-complete` nor a summary. Its
//!    result is `segment-incomplete`, with the path of the `.incomplete.h5` file.
//!    `segment-incomplete-queued` comes before it.
//! 9. Both events of the `acknowledgement` come before any result, also after
//!    low-failed and if the capture was cut off.
//! 10. There is one result, and it is final. A writer that tries again reports
//!     `writer-failure` only when it gives up. After the result come only
//!     `capacity-released`, `publication-continuity` and `publication-drained`,
//!     and what speaks against a recording that is not valid.
//! 11. The summary is not valid if anything speaks against the recording,
//!     whichever of the two is written first: a fault that names it, a fault that
//!     is written before its `capture-complete` or its request, or a low-failed
//!     `acknowledgement`. So the summary is decided under the lock of rule 2.
//!
//! Faults. These are `integrity-fault`, `frame-loss` observed,
//! `acquisition-stopped` if it has faults, and `shutdown-requested` if its reason
//! is one:
//!
//! 12. A fault spoils every recording of its acquisition whose request or
//!     `capture-complete` comes after it, also if it names another one. So the
//!     `capture-complete` of a good recording comes before the faults that
//!     happened after its last frame. A fault that spoiled a capture and is found
//!     only after its `capture-complete` names it.
//! 13. The steps of a recovery come in this order: the first fault,
//!     `recovery-started`, `recovery-acquisition-stopped`, `recovery-restarting`,
//!     `startup`, `recovery-history-ready` and `recovery-complete`. The
//!     `acquisition-stopped` comes before `recovery-acquisition-stopped`.
//!     `recovery-retry` comes after the `front-gpio-startup` of the attempt that
//!     it ends, and before the `recovery-complete` or `recovery-cancelled` of its
//!     recovery. An attempt that ends like that has no `startup`. After a new
//!     fault, all steps come again, after those that the recovery before it still
//!     writes.
//! 14. `recovery-cancelled` comes only after `recovery-started`, as the last step
//!     of a recovery that is not complete. The session has failed if the reason is
//!     not the operator, or if the operator stops it after a fault and before the
//!     recovery.
//!
//! # Explicit tuning restarts
//!
//! Version 2 sessions that set `explicit_restarts` on `tuning-unlocked` keep
//! that choice throughout the run. The older form can reset the counters while
//! unlocked without announcing another acquisition. Only that form can change
//! the settings of an acquisition in place.
//!
//! 15. Before unlocking, finish every recording and release its capacity.
//!     Keep admission closed until `tuning-locked`. After a clean
//!     `acquisition-stopped`, write `tuning-restarting` with the old acquisition
//!     and revision, the next acquisition number and the safe output states.
//!     This advances the acquisition in place of rule 5's `recovery-restarting`.
//!     A fault still requires recovery, with admission closed on return.
//! 16. After a successful Apply, write `configuration-applied` with the new
//!     revision before any startup evidence. An unchanged restart keeps the
//!     revision. In both cases `startup` repeats the applied settings, then
//!     `hardware-configuration` and `acknowledgement-startup` confirm the new
//!     acquisition. Apply leaves tuning unlocked. Lock needs a separate restart
//!     with the same revision. Report the full fresh pre-trigger count on
//!     `tuning-locked`, including zero for a zero-length window.
//!     A failed open gets `tuning-operation-failed` with action `apply`,
//!     `lock` or `restore`. If it used any cameras, stop them and write another
//!     restart before the next attempt. Restoring settings leaves tuning
//!     unlocked even when the restoration starts a new acquisition. A file
//!     error cannot end a camera attempt.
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
