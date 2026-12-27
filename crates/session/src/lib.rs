//! Owns a recording session from the start of the pulses to its last recording.
//!
//! Whoever starts a session opens the cameras, creates the run directory and hands both
//! over with a [`Plan`]. From then on [`Session`] decides about everything: which requests
//! are accepted, when the acknowledgement rises, what belongs to a recording, when it gets
//! its final name and how the session ends. It tells all of this in the events of
//! `cam-recorder-events`, which it gives to an [`EventSink`], and it knows neither a terminal
//! nor a command line.
//!
//! ```text
//! camera process ─┐                      ┌─> session log
//! keys, signals ──┤                      ├─> camera process
//! run directory ──┼─> Session ─> Core ───┼─> run directory
//! writers ────────┘   one loop           └─> writers
//! ```
//!
//! # One owner
//!
//! `Core` has the whole state and takes one message after the other. It has no thread, no
//! clock and no file, and what has to be done leaves it in one queue. So a request that is
//! accepted is in the log before the acknowledgement is ordered, and every order of messages
//! can be tested.
//!
//! The loop of [`Session::capture`] takes the images, so nothing in it waits for a disk. The
//! run directory has a thread of its own, and so has each writer.
//!
//! # When a request is accepted
//!
//! The newest group is its boundary, and the next one has the first images after it. An empty
//! queue can hide groups still in the driver or being copied. Once the file name is reserved,
//! the session asks the camera process to drain those groups. The answer follows them in the
//! same queue. The original deadline covers both the reservation and the drain.
//!
//! # When a recording gets its final name
//!
//! 1. Its images are proven to belong together, or it is known that they never will be.
//! 2. The file is written and compared with the images.
//! 3. Every counter of the board that ever had a value was read once more after its last
//!    image, and nothing that is known by then contradicts the file. Otherwise the file is changed first.
//! 4. The writer gets a permission that can be withdrawn until it is used. So a fault that is
//!    noticed while the disk hangs still counts.
//!
//! A fault can still speak against a recording that has its final name. The file stays, and
//! the log and the [`Outcome`] name it.
//!
//! # When a counter is overdue
//!
//! The camera process can hang in a reading, and no message says so. So the images tell the
//! time: a counter is overdue once groups show that the camera process has been at work for
//! longer than the limit since the last good reading of that counter. This is checked with
//! every group, before anything else is accepted or published. A longer pause between two
//! groups only counts in part, and the pulse counter is not expected while the recorder is
//! behind with reading, because the camera process leaves out its readings then. If no group
//! comes at all, the camera process reports a fault or its supervisor ends it.
//!
//! # Faults
//!
//! The pulses are stopped at the first fault. What was accepted and can be proven is finished,
//! and the session ends by default. With [recovery enabled](Session::enable_recovery),
//! [retire](Session::retire) each acquisition after cleanup. While waiting to open, call
//! [service](Session::service). Register each process with [opening](Session::opening)
//! before asking it to open cameras. Check [disposition](Session::disposition) before every open
//! and start. [Restart](Session::restart) checks the replacement before pool handover.
//! [Finish](Session::finish_retired) once after the final retirement.
//!
//! # What connects here later
//!
//! A live preview gets the groups in the loop of [`Session::capture`], before the session
//! takes them. Camera tuning is another reason to stop the pulses and to start them again
//! with another [`Revision`], which every recording takes from the moment of its acceptance.
#![deny(clippy::print_stdout, clippy::print_stderr)]

mod core;
mod counters;
mod files;
mod groups;
mod permission;
mod plan;
mod resources;
mod run;
mod writers;

pub use core::{Admission, Disposition, Outcome, Pauses, Problem, RestartPurpose};
pub use files::{PendingSnapshot, Snapshot};
pub use plan::{Limits, Plan, PlanError, Revision};
pub use run::{Ended, EventSink, Report, Session};

#[cfg(test)]
mod tests;
