//! What a page shows.

use cam_recorder_config::TunedValues;
use cam_recorder_model::CameraName;

use crate::{apply::ApplyReport, command::Version, limits::FieldError, rate::Conflict};

/// How far tuning is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Recording is possible.
    Locked,
    /// Accepted recordings are being finished.
    Draining,
    Unlocked,
    Applying,
    /// Starting or ending a full-sensor preview.
    ChangingPreview,
    /// The history is being filled again, or the cameras are not back yet.
    Locking,
    /// The recorder stops. No recording and no command is accepted any more.
    Stopping,
}

/// What is known about the settings of the cameras.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CameraState {
    /// They have the settings of the current revision.
    Verified,
    /// An Apply or a preview is changing them.
    Changing,
    /// Live images use temporary settings with this camera's whole sensor.
    Previewing(CameraName),
    /// They stopped and are being opened again.
    Recovering,
    /// They are stopped or have other settings, for this reason. An Apply is needed.
    Unverified(String),
}

/// What is known about the session file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileState {
    /// It says [`Status::saved`], unless somebody else changed it since then.
    Known,
    /// The same, but for this reason it could be an older one after a power failure. To
    /// save again settles it.
    NotSynced(String),
    /// It has to be checked, for this reason. To reload it settles that.
    Unknown(String),
}

/// The last command that changed something.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Operation {
    pub client: String,
    pub id: String,
    /// [`Request::name`](crate::Request::name)
    pub name: &'static str,
    pub state: OperationState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OperationState {
    Running,
    Complete,
    Failed(String),
    /// The recorder began to stop.
    Cancelled,
}

/// Everything that a page shows.
#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    /// Another one after every change of anything in here.
    pub version: Version,
    pub phase: Phase,
    pub cameras: CameraState,
    /// The tab in control, which may be closed already.
    pub controller: Option<String>,
    pub revision: u32,
    /// The settings of the revision, whatever the cameras have at the moment.
    pub applied: TunedValues,
    /// Every setting of the revision that the cameras or the board rounded. If the value
    /// is the one from before an Apply, the operator sees here that the change had no
    /// effect.
    pub rounded: Vec<FieldError>,
    pub draft: TunedValues,
    /// What the session file said when it was last read or saved.
    pub saved: TunedValues,
    pub file: FileState,
    pub has_unapplied_changes: bool,
    /// Whether the session file has other settings than the revision, or can have them.
    pub has_unsaved_changes: bool,
    /// The values of the draft that the cameras cannot have. Only a draft from the
    /// session file can have some.
    pub invalid: Vec<FieldError>,
    /// Why the values of the draft do not fit together, as far as it is known.
    pub conflict: Option<Conflict>,
    pub waiting_for_input: bool,
    pub operation: Option<Operation>,
    pub last_apply: Option<ApplyReport>,
}
