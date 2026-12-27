//! Saves changed camera settings into the session file of the operator.
//!
//! [`SessionFile`] remembers what the file contained when it was read. Applying
//! settings never touches it. [`SessionFile::save`] writes the settings that the
//! cameras confirmed, [`SessionFile::reload`] reads the file again after somebody
//! edited it.
//!
//! # What a save keeps
//!
//! Only settings that have another value for some camera are written. Every other byte
//! stays, which includes comments, order, units and line breaks. If more than half of
//! the cameras share the new value, it goes to `[camera]`, any other one to its camera.
//! Where a value moved away from a comment, a comment with the old line stays.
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
//! # Limits
//!
//! - Just before the file is replaced, a save looks at it for the last time. A change
//!   by another program between these two steps, which follow each other at once, is
//!   lost. The same holds for an editor that opened the file before the save and writes
//!   into it afterwards: it writes into the old file, which has no name any more.
//! - If the program is killed while it saves, the unfinished new file can stay next to
//!   the session file, as `.session.toml.XXXXXX.tmp` for `session.toml`. Nothing reads
//!   or removes it, and it can be deleted when no recorder is saving.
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
pub use save::{SaveError, SaveProblem, Saved};

use std::path::{Path, PathBuf, absolute};

use cam_recorder_config::{AppliedSession, LoadError, LoadedSession, RequestedSession};

/// A session file as it was last read or written by this program.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionFile {
    loaded: LoadedSession,
    /// The absolute path that the operator gave, which can be a link.
    opened: PathBuf,
}

impl SessionFile {
    pub fn read(path: &Path) -> Result<Self, LoadError> {
        cam_recorder_config::load(path).map(|loaded| Self::loaded(path, loaded))
    }

    /// The session that was loaded from `path`, which can be a link to the file.
    pub fn loaded(path: &Path, loaded: LoadedSession) -> Self {
        // Only an empty path has no absolute one, and nothing can be loaded from it.
        let opened = absolute(path).unwrap_or_else(|_| loaded.path.clone());
        Self { loaded, opened }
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
