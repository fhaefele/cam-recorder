//! Telling the content of a file from another one under the same name.

use std::{
    fs::Metadata,
    hash::{DefaultHasher, Hash, Hasher},
    path::Path,
    time::SystemTime,
};

/// Changes when the file is written to or replaced by another one.
///
/// On Unix, a new name or other permissions count as a change too. On other
/// systems it stays the same if somebody overwrites a file in place with content
/// of the same length and sets back its time of modification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileState {
    file: system::File,
    bytes: u64,
    modified: Option<SystemTime>,
    /// Of the content or of anything else about the file. Nobody can set it.
    changed: Option<system::Time>,
}

impl FileState {
    pub(crate) fn of(metadata: &Metadata) -> Self {
        Self {
            file: system::file(metadata),
            bytes: metadata.len(),
            modified: metadata.modified().ok(),
            changed: system::changed(metadata),
        }
    }

    /// The same for a file that was not written to as far as length and time of
    /// modification tell. This is no proof, but good enough to find the file again
    /// if its name has changed.
    pub(crate) fn file_key(&self) -> String {
        let mut hasher = DefaultHasher::new();
        (self.file, self.bytes, self.modified).hash(&mut hasher);
        format!("{:x}", hasher.finish())
    }

    /// Whether an open file has the same content as before. If it has lost its last
    /// name, that was the last change, and nobody can open it any more.
    pub(crate) fn is_still(&self, metadata: &Metadata) -> bool {
        let mut now = Self::of(metadata);
        if system::is_deleted(metadata) {
            now.changed = self.changed;
        }
        now == *self
    }
}

/// The same for all names of a file.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Identity(system::Identity);

impl Identity {
    pub(crate) fn of(path: &Path, metadata: &Metadata) -> Self {
        Self(system::identity(path, metadata))
    }
}

#[cfg(unix)]
mod system {
    use std::{fs::Metadata, os::unix::fs::MetadataExt, path::Path};

    /// Device and inode.
    pub(super) type File = (u64, u64);
    pub(super) type Identity = File;
    /// Seconds and nanoseconds.
    pub(super) type Time = (i64, i64);

    pub(super) fn file(metadata: &Metadata) -> File {
        (metadata.dev(), metadata.ino())
    }

    pub(super) fn changed(metadata: &Metadata) -> Option<Time> {
        Some((metadata.ctime(), metadata.ctime_nsec()))
    }

    pub(super) fn is_deleted(metadata: &Metadata) -> bool {
        metadata.nlink() == 0
    }

    pub(super) fn identity(_: &Path, metadata: &Metadata) -> Identity {
        file(metadata)
    }
}

/// The number of a file and the time of its last change are not available here.
#[cfg(not(unix))]
mod system {
    use std::{
        fs::Metadata,
        path::{Path, PathBuf},
        time::SystemTime,
    };

    /// The time of creation. A file can inherit it from one that had the same
    /// name seconds before.
    pub(super) type File = Option<SystemTime>;
    pub(super) type Identity = PathBuf;
    pub(super) type Time = SystemTime;

    pub(super) fn file(metadata: &Metadata) -> File {
        metadata.created().ok()
    }

    pub(super) fn changed(_: &Metadata) -> Option<Time> {
        None
    }

    pub(super) fn is_deleted(_: &Metadata) -> bool {
        false
    }

    pub(super) fn identity(path: &Path, _: &Metadata) -> Identity {
        path.canonicalize().unwrap_or_else(|_| path.into())
    }
}
