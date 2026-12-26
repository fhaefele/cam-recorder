//! Telling the content of a file from another one under the same name.

use std::{fs::Metadata, path::Path, time::SystemTime};

/// Changes when the file is written to or replaced by another one.
///
/// It stays the same only if somebody overwrites a file in place with content of
/// the same length and sets back its time of modification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileState {
    file: system::File,
    bytes: u64,
    modified: Option<SystemTime>,
}

impl FileState {
    pub(crate) fn of(metadata: &Metadata) -> Self {
        Self {
            file: system::file(metadata),
            bytes: metadata.len(),
            modified: metadata.modified().ok(),
        }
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

    pub(super) fn file(metadata: &Metadata) -> File {
        (metadata.dev(), metadata.ino())
    }

    pub(super) fn identity(_: &Path, metadata: &Metadata) -> Identity {
        file(metadata)
    }
}

/// The number of a file is not available here.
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

    pub(super) fn file(metadata: &Metadata) -> File {
        metadata.created().ok()
    }

    pub(super) fn identity(path: &Path, _: &Metadata) -> Identity {
        path.canonicalize().unwrap_or_else(|_| path.into())
    }
}
