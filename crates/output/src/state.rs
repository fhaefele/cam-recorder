//! What is known about the file of a segment.

use std::{fmt, path::PathBuf};

use crate::directory::NameState;

/// The state of a segment file, found out in one go.
///
/// Every decision about the file and every message about it follows from this.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileState {
    /// Whether the recorder gave the file its final name. This stays true
    /// whatever happens to the name later.
    pub published: Published,
    /// What has the final name now, also if another program put it there.
    pub final_name: NameState,
    /// What has the temporary name now.
    pub temporary_name: NameState,
    pub data: DataLocation,
    pub durability: Durability,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Published {
    /// The recorder did not try to give the file its final name.
    No,
    /// The recorder tried it and failed. The file must not be changed any more,
    /// because a network file system can report an error although others see the
    /// recording under its final name.
    Failed,
    /// The recording is complete and must not be changed any more.
    Yes,
}

/// How to reach the data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataLocation {
    /// The path of the file. This process may have lost the right to enter one
    /// of the directories.
    At(PathBuf),
    /// The file has another name that is not known, or the system could not
    /// tell.
    Unknown,
    /// The file has no name left. Its data is gone once it is closed.
    Lost,
}

/// What a power failure would leave of the file, if the disk keeps what it
/// reports as synced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Durability {
    /// All of its data under a name that leads to it now.
    Synced,
    /// Possibly nothing.
    NotSynced,
    /// The disk failed to store the data. Parts of it may be missing already.
    Damaged,
}

/// Where the data is and what may still happen to it, as sentences that follow
/// a message.
impl fmt::Display for FileState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.data {
            DataLocation::At(path) => write!(f, ". Its data is in {}", path.display())?,
            DataLocation::Unknown => f.write_str(". Where its data is now is not known")?,
            DataLocation::Lost => {
                return f.write_str(". No file name leads to its data any more, so it is lost");
            }
        }
        self.durability.fmt(f)
    }
}

impl fmt::Display for Durability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Synced => Ok(()),
            Self::NotSynced => f.write_str(". It may be lost in a power failure"),
            Self::Damaged => {
                f.write_str(". Parts of it may be missing, because the disk did not store them")
            }
        }
    }
}
