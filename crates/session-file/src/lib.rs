//! Saves changed camera settings into the session file of the operator.
//!
//! [`SessionFile`] remembers what the file contained when it was read. Applying
//! settings never touches it. [`SessionFile::save`] writes the settings that the
//! cameras confirmed, [`SessionFile::reload`] reads the file again after somebody
//! edited it.
//!
//! # What a save keeps
//!
//! Only the values of changed settings are replaced. Every other byte stays,
//! which includes comments, order, units and line breaks. A value that more than half
//! of the cameras share goes to `[camera]`, any other one to each camera.
//!
//! # What a save refuses
//!
//! A file that is gone or has other content than when it was read, one that must not
//! be written, and one whose owner or rights the new file could not have.
//! The file is replaced in one step after the new one was written, synced and read
//! again. So there is always a complete file, also after a crash or on a full disk.
//!
//! A file with several names (hard links) gets its new content only under the name
//! that the session was read from.

mod document;
mod edit;
mod reload;
mod save;
#[cfg(test)]
mod tests;

pub use reload::ReloadError;
pub use save::{SaveError, SaveProblem, Saved};

use std::path::Path;

use cam_recorder_config::{AppliedSession, LoadError, LoadedSession, RequestedSession};

/// A session file as it was last read or written by this program.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionFile {
    loaded: LoadedSession,
}

impl From<LoadedSession> for SessionFile {
    fn from(loaded: LoadedSession) -> Self {
        Self { loaded }
    }
}

impl SessionFile {
    pub fn read(path: &Path) -> Result<Self, LoadError> {
        cam_recorder_config::load(path).map(Self::from)
    }

    /// The absolute path without links. A link that led here stays when the file is
    /// saved.
    pub fn path(&self) -> &Path {
        &self.loaded.path
    }

    /// What the file says, which is not what the cameras do.
    pub fn session(&self) -> &RequestedSession {
        &self.loaded.session
    }
}

/// A complete session file for the operator to download.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Export {
    pub file_name: &'static str,
    pub content: String,
}

impl Export {
    /// All settings in effect. The recording directory is absolute, so the file can be
    /// stored anywhere.
    pub fn new(applied: &AppliedSession) -> Self {
        Self {
            file_name: "tuned-session.toml",
            content: applied.effective_toml().to_owned(),
        }
    }
}
