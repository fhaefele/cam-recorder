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
//!
//! # Editing a readout region
//!
//! [`Request::EditRegion`] temporarily shows one camera's whole sensor. It uses the
//! applied settings and reduces the rate to the preview rate where possible. As for
//! an Apply, the whole group must confirm the settings before images start. Only
//! [`CameraTask::Preview`] starts these images. They belong to no recording or revision.
//!
//! While [`CameraState::Previewing`], a tab can stage edits. Save and Export still use
//! the current revision. Before Apply or Lock, the controlling tab (also after takeover)
//! must send [`Request::EndRegionEdit`]. This restores and checks the current revision
//! without changing the draft. A camera fault ends the preview too.
//!
//! # What the session has to do
//!
//! The session is the thread that owns the cameras. [`Tuning`] can only be right if the
//! session follows these rules. The types cover the first group as far as they can.
//!
//! **Work and its results**
//!
//! - Give every [`Tuning`] a new [`RunId`]. Then no late result of an earlier one counts.
//! - Do every [`Action`] and report its end with the method that its task names.
//! - After a fault of the cameras, give up the open [`CameraAction`] and never report it.
//!   A [`LastingAction`] always has to be reported, also if it failed. Otherwise every
//!   later command is refused. Only one for the session file can be late, see below.
//! - Report [`NotStarted`] only if nothing at all was stopped or written. After the first
//!   change there is always a [`Trial`], if need be [`Trial::unknown`]. Report
//!   [`NoReport::NotSet`] only for a camera to which nothing was written. If that is not
//!   certain, leave the camera out.
//! - Check memory and disk space for new settings before [`CameraTask::Configure`]
//!   changes anything.
//! - Do not wait for a [`LastingAction`] on the thread that receives images.
//!
//! **What is read back**
//!
//! - Every value of a [`Trial`] comes from the hardware after everything was written. The
//!   rates of the cameras are read after that, too. The hardware identifier is the one
//!   that the camera itself reports.
//! - [`Tuning::new`] gets such a trial as well. If it is refused, the session does not
//!   start.
//!
//! **Faults**
//!
//! - Call [`Tuning::cameras_lost`] for every fault, also for one while the cameras are
//!   being opened again. From then on the images of before belong to no new recording.
//! - Then open the cameras with the settings of [`Tuning::current`], leave the images
//!   stopped, and call [`Tuning::recovered`] with the identifier of that fault. The
//!   returned action starts the images.
//! - For another attempt call [`Tuning::cameras_lost`] again. To give up, report what was
//!   read back, or [`Trial::unknown`]. The operator can then apply settings, so
//!   [`CameraTask::Configure`] has to open cameras that are closed.
//! - If [`Tuning::restart_failed`] returns true, treat it as a fault: nothing else brings
//!   the recorder back without an operator.
//!
//! **Images and recordings**
//!
//! - Ask [`Tuning::may_record`] for every request, with the time at which it was detected
//!   and not at which it is handled. Both times come from the monotonic clock of the host.
//! - So nothing has to wait for a key that is half read when [`Tuning::ready`] is called.
//!   A request of the keyboard has the time of the first byte, which is not later than the
//!   call, and is refused. The same holds for a level of Front GPI0 that has not lasted for
//!   the debounce time. But the input needs its first sample before, because a change
//!   before that cannot be noticed.
//! - Take the time for [`Tuning::ready`] when it is called. A key counts from the moment
//!   at which the recorder reads it. If the thread of the keyboard gets no processor time,
//!   a key that was pressed just before that moment can count as a later one.
//! - Describe a recording with [`Tuning::current`] as it is when the recording is accepted.
//! - [`CameraTask::Restart`] empties the history and forgets every request from before.
//! - If the operator unlocks the settings while the history is filled, the images go on.
//!   [`Tuning::restart_failed`] is still needed if they fail.
//! - [`CameraTask::Commit`] writes the file of the revision before the images start. If its
//!   number is taken, use a higher one and report that. The file stays if the images then
//!   fail or a fault comes first, so it does not prove that its settings were in effect.
//!   Only those of [`Tuning::current`] were.
//!
//! **The session file**
//!
//! - Report the settings that the file has after a save, not those that were to be saved,
//!   and the reason if the disk did not confirm it.
//! - Report [`FileProblem::AsKnown`] only if the file certainly did not change. For a save,
//!   `SaveProblem::is_file_as_known` of the session file says that. A reload that failed
//!   is always [`FileProblem::Unknown`].
//! - If a save does not come back, for example from a network disk, call
//!   [`Tuning::file_overdue`] after some seconds, so that the operator can change settings
//!   and record again. Do not report its end before it ended: a save that hangs can still
//!   replace the file. If a second one ran before that, the first one would put its older
//!   settings over the newer ones. That is why [`Tuning`] refuses it.
//! - If the thread of a save ended without a result, read the file again and report what
//!   it says, with a reason why the disk may not have confirmed it. If that fails as well,
//!   report [`FileProblem::Unknown`].
//! - A reload changes only the draft. The cameras keep their settings until an Apply.
//!
//! **For the server**
//!
//! - Limit the length of the names of tabs and of the identifiers of commands. The last
//!   128 are kept.
//! - Send a new [`Status`] whenever its version changes. A tab sends the version with every
//!   command. After [`RefusalReason::OtherRun`] it has to load the state again.
//! - Send the [`RunId`] as 32 hexadecimal digits. Send the 64-bit counters in a
//!   [`Lease`] and a [`Version`] as text too, because a number in a browser has 53 bits.
//! - Keep all digits of a number in JSON. A draft that comes back with another last digit
//!   counts as changed.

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
    Action, CameraAction, CameraActionId, CameraTask, Committed, FileContent, FileProblem,
    LastingAction, LastingActionId, LastingTask, RecoveryId, Revision, RunId,
};
pub use apply::{
    ApplyReport, ApplyResult, CameraOutcome, CameraReport, NoReport, NotStarted, Rejected, Trial,
    TriggerReadback, judge,
};
pub use command::{Accepted, Command, Handled, Lease, Refusal, RefusalReason, Request, Version};
pub use control::{LiveControl, Tuning};
pub use field::{CameraField, Field, UnknownField, changes};
pub use limits::{CameraRanges, FieldError, Limits, Problem, SettingRange, check_draft};
pub use rate::{
    AFTER_EXPOSURE_US, CameraSpeed, Conflict, Suggestion, SuggestionKind, check_exposure,
    check_rate, estimated_readout_us,
};
pub use region::{from_upright, nearest_region, smaller_region, to_upright};
pub use status::{CameraState, FileState, Operation, OperationState, Phase, Status};
