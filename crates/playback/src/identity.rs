//! What stays the same if a file or a recording gets another name.

use crate::{alignment::Alignment, transfer_times::Observed};
use cam_recorder_recording::Recording;
use std::{
    fmt::{self, Write},
    fs::Metadata,
    hash::{DefaultHasher, Hash, Hasher},
    path::Path,
};

/// The same for all names of a file. Another file can have it after this one was
/// deleted.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileIdentity(system::Identity);

impl FileIdentity {
    pub(crate) fn of(path: &Path, metadata: &Metadata) -> Self {
        Self(system::identity(path, metadata))
    }
}

/// Tells recordings apart by everything that they say about themselves, such as
/// the request, its time and the numbers and transfer times of all frames, and by
/// what contradicts these. Samples do not count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ContentKey(u64);

impl ContentKey {
    pub(crate) fn of(recording: &Recording, observed: &Observed) -> Self {
        let mut hashed = Hashed(DefaultHasher::new());
        observed.hash(&mut hashed.0);
        let contradiction = recording.findings().against_frames();
        let contradiction = contradiction.map(ToString::to_string);
        contradiction.hash(&mut hashed.0);
        let contents = recording.contents();
        // The sink takes everything.
        let _ = write!(hashed, "{contents:?}");
        Self(hashed.0.finish())
    }
}

/// Tells the alignments of a recording apart, which also depend on the log of its
/// session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AlignmentKey(u64);

impl AlignmentKey {
    pub(crate) fn of(alignment: &Alignment) -> Self {
        let mut hasher = DefaultHasher::new();
        alignment.hash(&mut hasher);
        Self(hasher.finish())
    }
}

struct Hashed(DefaultHasher);

impl Write for Hashed {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.0.write(text.as_bytes());
        Ok(())
    }
}

#[cfg(unix)]
mod system {
    use std::{fs::Metadata, os::unix::fs::MetadataExt, path::Path};

    /// Device and inode.
    pub(super) type Identity = (u64, u64);

    pub(super) fn identity(_: &Path, metadata: &Metadata) -> Identity {
        (metadata.dev(), metadata.ino())
    }
}

/// The number of a file is not available here.
#[cfg(not(unix))]
mod system {
    use std::{
        fs::Metadata,
        path::{Path, PathBuf},
    };

    pub(super) type Identity = PathBuf;

    pub(super) fn identity(path: &Path, _: &Metadata) -> Identity {
        path.canonicalize().unwrap_or_else(|_| path.into())
    }
}
