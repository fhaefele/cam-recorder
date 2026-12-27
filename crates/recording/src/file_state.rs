//! Telling the content of a file from what it had before.

use std::{fs::Metadata, time::SystemTime};

/// Changes when the file is written to or replaced by another one.
///
/// On Unix, a new name or other permissions count as a change too. On other
/// systems it stays the same if somebody overwrites a file in place with content
/// of the same length and sets back its time of modification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileState {
    file: system::File,
    bytes: u64,
    modified: Option<SystemTime>,
    /// Of the content or of anything else about the file. Nobody can set it.
    changed: Option<system::Time>,
}

/// What is different about a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Change {
    Content,
    /// Only its name or permissions, or its content by somebody who hides that.
    PerhapsOnlyName,
}

impl FileState {
    pub fn of(metadata: &Metadata) -> Self {
        Self {
            file: system::file(metadata),
            bytes: metadata.len(),
            modified: metadata.modified().ok(),
            changed: system::changed(metadata),
        }
    }

    /// Whether nothing else than the name or the permissions is different, as far
    /// as the system tells. Somebody can hide a change of the content like that, so
    /// only the content itself proves that it is the same.
    pub fn seems_renamed_from(&self, before: &Self) -> bool {
        let changed = before.changed;
        *self != *before && Self { changed, ..*self } == *before
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// The same for all names of one file and different for any two files, where
    /// the system tells it.
    pub fn identity(&self) -> Option<(u64, u64)> {
        system::identity(self.file)
    }

    /// Compares an open file with what it was before. If it has lost its last
    /// name, that was the last change, and nobody can open it any more.
    pub(crate) fn change(&self, metadata: &Metadata) -> Option<Change> {
        let now = Self::of(metadata);
        if now == *self {
            None
        } else if !now.seems_renamed_from(self) {
            Some(Change::Content)
        } else if system::is_deleted(metadata) {
            None
        } else {
            Some(Change::PerhapsOnlyName)
        }
    }
}

#[cfg(unix)]
mod system {
    use std::{fs::Metadata, os::unix::fs::MetadataExt};

    /// Device and inode.
    pub(super) type File = (u64, u64);
    /// Seconds and nanoseconds.
    pub(super) type Time = (i64, i64);

    pub(super) fn file(metadata: &Metadata) -> File {
        (metadata.dev(), metadata.ino())
    }

    pub(super) fn identity(file: File) -> Option<(u64, u64)> {
        Some(file)
    }

    pub(super) fn changed(metadata: &Metadata) -> Option<Time> {
        Some((metadata.ctime(), metadata.ctime_nsec()))
    }

    pub(super) fn is_deleted(metadata: &Metadata) -> bool {
        metadata.nlink() == 0
    }
}

/// The number of a file and the time of its last change are not available here.
#[cfg(not(unix))]
mod system {
    use std::{fs::Metadata, time::SystemTime};

    pub(super) type File = Option<SystemTime>;
    pub(super) type Time = SystemTime;

    /// The time of creation. A file can inherit it from one that had the same
    /// name seconds before.
    pub(super) fn file(metadata: &Metadata) -> File {
        metadata.created().ok()
    }

    /// Two files can have been created at the same time.
    pub(super) fn identity(_: File) -> Option<(u64, u64)> {
        None
    }

    pub(super) fn changed(_: &Metadata) -> Option<Time> {
        None
    }

    pub(super) fn is_deleted(_: &Metadata) -> bool {
        false
    }
}
