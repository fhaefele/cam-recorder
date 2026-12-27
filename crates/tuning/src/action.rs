//! What the owner of the cameras has to do for [`Tuning`](crate::Tuning).
//!
//! The types separate what a fault of the cameras ends from what it does not:
//! a [`CameraAction`] is given up when [`cameras_lost`](crate::Tuning::cameras_lost) is
//! called, a [`LastingAction`] always has to be reported.

use cam_recorder_config::{AppliedSession, RequestedSession};

/// Names one run of the recorder, so that nothing from an earlier one can fit: a late
/// result, or a browser tab that was open before the recorder started again.
///
/// It must be another one for each [`Tuning`](crate::Tuning), for example a random number.
/// The time alone is not enough, because a clock can be set back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RunId(pub u64);

/// Names one [`CameraAction`]. A result with an older one is ignored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CameraActionId(pub(crate) RunId, pub(crate) u64);

/// Names one [`LastingAction`]. A result with an older one is ignored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LastingActionId(pub(crate) RunId, pub(crate) u64);

/// Names one attempt to open the cameras again after a fault. A result with an older
/// one is ignored, because the cameras can have lost their settings since then.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RecoveryId(pub(crate) RunId, pub(crate) u64);

/// Something that has to be done now.
#[derive(Clone, Debug, PartialEq)]
#[must_use = "an action that is not done keeps recording locked out"]
pub enum Action {
    Cameras(CameraAction),
    Lasting(LastingAction),
}

/// Work with the cameras. There is at most one at a time: a new one replaces the old
/// one, and a fault of the cameras ends it without a report.
#[derive(Clone, Debug, PartialEq)]
#[must_use = "an action that is not done keeps recording locked out"]
pub struct CameraAction {
    pub id: CameraActionId,
    pub task: CameraTask,
}

/// Work that a fault of the cameras does not end. Its result must always be reported,
/// also a failure, because nothing else can go on before. For the session file,
/// [`file_overdue`](crate::Tuning::file_overdue) lets the operator go on earlier.
#[derive(Clone, Debug, PartialEq)]
#[must_use = "an action that is not done keeps tuning busy"]
pub struct LastingAction {
    pub id: LastingActionId,
    pub task: LastingTask,
}

#[derive(Clone, Debug, PartialEq)]
pub enum CameraTask {
    /// Check whether there is enough memory and disk space for these settings. If not,
    /// report [`NotStarted`](crate::NotStarted) and leave everything as it is, also an
    /// open [`Self::Restart`].
    ///
    /// Then stop the images, write the settings to all cameras and the board, read
    /// everything back and call [`configured`](crate::Tuning::configured). The images
    /// stay stopped.
    Configure(Box<RequestedSession>),
    /// Store these settings as a new file in the run directory, start live images with
    /// them and call [`committed`](crate::Tuning::committed).
    Commit(Box<Revision>),
    /// Start live images with the settings of the current revision, which the cameras
    /// have again, and call [`resumed`](crate::Tuning::resumed).
    Resume,
    /// Start images with an empty history and forget all requests for recordings.
    ///
    /// Call [`ready`](crate::Tuning::ready) when the history is full and Front GPI0 has
    /// its first sample, if it is used. Or call
    /// [`restart_failed`](crate::Tuning::restart_failed). If the operator unlocks the
    /// settings before that, the images go on, and a failure still has to be reported.
    Restart,
}

#[derive(Clone, Debug, PartialEq)]
pub enum LastingTask {
    /// Finish all accepted recordings with their files, then call
    /// [`drained`](crate::Tuning::drained). A recording that failed is finished, too.
    Drain,
    /// Write these settings to the session file and call
    /// [`file_done`](crate::Tuning::file_done).
    Save(Box<AppliedSession>),
    /// Read the session file again and call [`file_done`](crate::Tuning::file_done). If
    /// that fails, it is not known what the file says.
    Reload,
}

/// What the session file says after a [`LastingTask::Save`] or a [`LastingTask::Reload`].
#[derive(Clone, Debug, PartialEq)]
pub struct FileContent {
    pub settings: RequestedSession,
    /// Why the disk did not confirm a save. The operator sees it until it confirms one.
    pub not_synced: Option<String>,
}

/// Why a [`LastingTask::Save`] or a [`LastingTask::Reload`] did not succeed, with what
/// that means for the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileProblem {
    /// The file is certainly as it was last read or saved.
    AsKnown(String),
    /// The file can say something else now: the save may have replaced it, or somebody
    /// else changed it.
    Unknown(String),
}

/// What the end of [`CameraTask::Commit`] means.
#[derive(Clone, Debug, PartialEq)]
#[must_use = "settings that are not in effect have to be taken back"]
pub enum Committed {
    /// The settings are now [`Tuning::current`](crate::Tuning::current).
    InEffect,
    TakeBack(CameraAction),
    /// The result came too late to matter.
    Ignored,
}

/// Settings that all cameras confirmed.
#[derive(Clone, Debug, PartialEq)]
pub struct Revision {
    /// 0 for those from the start of the session.
    pub number: u32,
    pub requested: RequestedSession,
    pub applied: AppliedSession,
}
