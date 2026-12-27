//! Saves changed camera settings into the session file of the operator.
//!
//! [`SessionFile`] remembers what the file contained when it was read. Applying
//! settings never touches it. [`SessionFile::save`] writes the settings that the
//! cameras confirmed, [`SessionFile::reload`] reads the file again after somebody
//! edited it.
//!
//! # What a save keeps
//!
//! A setting that changed for no camera stays exactly as it is. If it changed for one
//! camera, its values for all cameras are arranged again: one that more than half of
//! them share goes to `[camera]`, any other one to its camera. So a line of a camera
//! whose own value is the same can move, too.
//!
//! Comments, order and line breaks stay, and so does the unit of a value that does not
//! change. Where a value moved away from a comment, a comment with the old line stays.
//! The comment of a common value also stays with the old line if a camera keeps that
//! value.
//!
//! A window that is written as a duration becomes a number of frames if the frame rate
//! changes, because it would mean another number then.
//!
//! The new file has the owner, the rights and the extended attributes of the old one,
//! including its access lists.
//!
//! # What a save refuses
//!
//! A file that is gone or has other content than when it was read, one that must not
//! be written, and one whose owner, rights or attributes the new file could not have.
//! The file is replaced in one step after the new one was written, synced and read
//! again. So there is always a complete file, also after a crash or on a full disk.
//!
//! A network file system can replace the file and still report an error. Then the save
//! looks at the file: with the new content it is saved, with the old one it is not. If
//! it has neither, the operator is told to look at it.
//!
//! # Links
//!
//! The two paths of a session follow opposite rules:
//!
//! - **The session file** must stay the one from the start. If the path that the
//!   operator gave leads elsewhere, a save and a reload are refused. The operator would
//!   not find the saved settings under that path, or would get those of another file.
//! - **The recording directory** is found once, at the start. A link to it can lead
//!   elsewhere afterwards. The running session still records to the first directory, and
//!   only a new session follows the link. A save and a reload take no notice of it.
//!
//! # After somebody else edited the file
//!
//! A save is refused until the file was read again. A reload changes nothing on the
//! cameras: it only gives the values that the file has now. The operator then has two
//! choices, and the page has to explain them:
//!
//! - **Take over the values of the file** with Apply. The cameras lose the settings that
//!   they have, unless the file has the same.
//! - **Keep the settings of the cameras** by discarding the values of the file. The next
//!   save then replaces those values in the file, so the edit of the other person is
//!   lost for every setting that can be tuned. Everything else in the file stays.
//!
//! # Limits
//!
//! - Just before the file is replaced, a save looks at it for the last time. A change
//!   by another program between these two steps, which follow each other at once, is
//!   lost. The same holds for an editor that opened the file before the save and writes
//!   into it afterwards: it writes into the old file, which has no name any more.
//! - If the program is killed while it saves, or if the directory is renamed or loses its
//!   rights at that moment, the unfinished new file can stay next to the session file,
//!   as `.session.toml.XXXXXX.tmp` for `session.toml`. Nothing reads or removes it, and
//!   it can be deleted when no recorder is saving.
//! - The value of a camera that is written in braces stays there, also if it is the
//!   common one now. A later edit of the common value does not reach this camera.
//! - A comment inside of a common value is lost with that value if the value is none
//!   that a camera could have. Such a value is allowed while no camera uses it.
//! - A file with several names (hard links) gets its new content only under the name
//!   that the session was read from.
//! - An attribute that the file system does not list is not noticed.
//! - The name of the unfinished file is 12 bytes longer, so a file whose own name is
//!   nearly as long as the file system allows cannot be saved.

mod document;
mod edit;
mod reload;
mod rights;
mod save;
#[cfg(test)]
mod tests;

pub use reload::ReloadError;
pub use save::{NotSynced, SaveError, SaveProblem, Saved};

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

    /// Whether the file gives these settings already, so that a save would not write it.
    pub fn has(&self, applied: &AppliedSession) -> bool {
        self.session().has_same_settings(applied)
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
