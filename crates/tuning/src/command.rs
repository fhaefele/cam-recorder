//! What a browser can ask for, and the replies.

use std::fmt;

use cam_recorder_config::TunedValues;
use cam_recorder_model::CameraName;

use crate::{
    action::{Action, RunId},
    field::{CameraField, Field},
    limits::FieldError,
    rate::SuggestionKind,
};

/// Names one stay of a tab in control. An older one is never valid again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Lease {
    pub run: RunId,
    pub number: u64,
}

/// Names one state of [`Tuning`](crate::Tuning).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Version {
    pub run: RunId,
    /// Rises with every change during a run.
    pub number: u64,
}

/// What a browser asks for.
///
/// Every command names the [`Status::version`](crate::Status::version) that the browser
/// last saw. If it arrives late, the state is another one and the command is refused.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Take control if nobody has it, or renew it.
    Claim { version: Version },
    /// Take control, whoever has it.
    TakeOver { version: Version },
    /// Anything else needs control.
    InControl {
        lease: Lease,
        version: Version,
        request: Request,
    },
}

impl Command {
    pub(crate) const fn version(&self) -> Version {
        match self {
            Self::Claim { version }
            | Self::TakeOver { version }
            | Self::InControl { version, .. } => *version,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    /// Give up control. Everything else stays as it is.
    Release,
    /// Lock recording out and finish the accepted recordings.
    Unlock,
    /// Replace the whole draft.
    Stage(TunedValues),
    /// Copy one setting of a camera to all others in the draft.
    Copy(CameraName, CameraField),
    /// Give one setting of the draft the value from the session file.
    Reset(Field),
    /// Give the draft the applied settings.
    Discard,
    UseSuggestion(SuggestionKind),
    /// Show the whole sensor of this camera while editing the draft.
    EditRegion(CameraName),
    /// Restore the current revision and leave the draft alone.
    EndRegionEdit,
    Apply,
    /// Allow recording again, once the history is fresh.
    Lock,
    /// Write the applied settings to the session file.
    Save,
    /// Read the session file into the draft.
    Reload,
}

impl Request {
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Unlock => "unlock",
            Self::Stage(_) => "stage",
            Self::Copy(..) => "copy",
            Self::Reset(_) => "reset",
            Self::Discard => "discard",
            Self::UseSuggestion(_) => "use-suggestion",
            Self::EditRegion(_) => "edit-region",
            Self::EndRegionEdit => "end-region-edit",
            Self::Apply => "apply",
            Self::Lock => "lock",
            Self::Save => "save",
            Self::Reload => "reload",
        }
    }
}

/// The reply to a command, and what the owner of the cameras has to do now.
#[derive(Debug)]
#[must_use = "an action that is not done keeps recording locked out"]
pub struct Handled {
    pub reply: Result<Accepted, Refusal>,
    pub action: Option<Action>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Accepted {
    pub version: Version,
    /// The lease for a command that took control.
    pub lease: Option<Lease>,
}

/// The command changed nothing.
#[derive(Clone, Debug, PartialEq)]
pub struct Refusal {
    pub reason: RefusalReason,
    /// The settings that are the reason.
    pub fields: Vec<FieldError>,
    pub version: Version,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RefusalReason {
    /// The recorder was started again. The page has to load the state and must not send
    /// the command again on its own.
    OtherRun,
    /// Another tab is in control. It can be taken over.
    OtherController,
    /// The tab is not in control, or not any more.
    NotInControl,
    /// The state changed since the browser last saw it.
    OutdatedVersion,
    /// A command with the same identifier was different.
    ReusedOperation,
    Busy,
    AlreadyUnlocked,
    NotUnlocked,
    /// The cameras stopped and are being opened again.
    CamerasRecovering,
    /// The settings of the cameras are not known. An Apply is needed.
    NotVerified,
    UnappliedChanges,
    NothingToApply,
    InvalidSettings,
    /// The session has no camera with this name.
    UnknownCamera,
    UnknownSensorSize,
    PreviewActive,
    NoPreview,
    NoSuggestion,
    ShuttingDown,
}

impl fmt::Display for RefusalReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::OtherRun => "the recorder was started again, load the page again",
            Self::OtherController => "another browser tab controls the settings",
            Self::NotInControl => "this browser tab does not control the settings any more",
            Self::OutdatedVersion => "the settings changed in the meantime, look at them again",
            Self::ReusedOperation => "another command had the same identifier",
            Self::Busy => "wait until the last command has finished",
            Self::AlreadyUnlocked => "the settings are unlocked already",
            Self::NotUnlocked => "unlock the settings first",
            Self::CamerasRecovering => "wait until the cameras are back",
            Self::NotVerified => "apply settings first, those of the cameras are not known",
            Self::UnappliedChanges => "apply or discard the changes first",
            Self::NothingToApply => "nothing was changed",
            Self::InvalidSettings => "the settings cannot be used",
            Self::UnknownCamera => "the session does not have this camera",
            Self::UnknownSensorSize => "the size of this camera's sensor is unknown",
            Self::PreviewActive => "finish editing the region first",
            Self::NoPreview => "no region is being edited",
            Self::NoSuggestion => "there is no such suggestion for these settings",
            Self::ShuttingDown => "the recorder is stopping",
        })
    }
}
