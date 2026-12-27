//! The names in a run directory and the way from a name to its file.

use cam_recorder_recording::{FileState, open_regular};
use std::{
    ffi::OsString,
    fs::{self, File, FileType},
    io,
    path::Path,
};

pub(crate) const LOG_NAME: &str = "runtime.jsonl";

/// Equal listings mean that nobody created, removed, replaced or wrote a file
/// between them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Listing {
    /// In the order of their names.
    pub(crate) entries: Vec<Entry>,
    /// Whether there are more than the limit.
    pub(crate) is_cut: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) name: OsString,
    pub(crate) kind: EntryKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EntryKind {
    File(FileState),
    /// What it is instead, in words.
    NoFile(&'static str),
    Unknown(String),
}

/// What a file is for, as far as its name tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Purpose {
    Log,
    Settings,
    /// Being written, or left by a killed recorder.
    UnfinishedSettings,
    Recording,
    Other,
}

impl Listing {
    pub(crate) fn of(directory: &Path, max_entries: usize) -> io::Result<Self> {
        let mut listing = Self::default();
        for entry in fs::read_dir(directory)? {
            if listing.entries.len() == max_entries {
                listing.is_cut = true;
                break;
            }
            let name = entry?.file_name();
            let kind = match EntryKind::of(&directory.join(&name)) {
                // It was renamed or removed since.
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => EntryKind::Unknown(error.to_string()),
                Ok(kind) => kind,
            };
            listing.entries.push(Entry { name, kind });
        }
        listing.entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(listing)
    }
}

impl Listing {
    pub(crate) fn log(&self) -> Option<&FileState> {
        let log = self.entries.iter().find(|entry| entry.name == LOG_NAME)?;
        match &log.kind {
            EntryKind::File(state) => Some(state),
            _ => None,
        }
    }
}

/// Opens the file that was listed, or finds nothing if another one has its name.
pub(crate) fn open_listed(path: &Path, listed: &FileState) -> io::Result<File> {
    let gone = || io::Error::new(io::ErrorKind::NotFound, "another file took its name");
    match open_regular(path) {
        Ok(file) if is_same(&FileState::of(&file.metadata()?), listed) => Ok(file),
        Err(error) if state_of(path, listed).is_some() => Err(error),
        _ => Err(gone()),
    }
}

/// The present state of the file that was listed, if it still has its name.
pub(crate) fn state_of(path: &Path, listed: &FileState) -> Option<FileState> {
    match EntryKind::of(path) {
        Ok(EntryKind::File(state)) if is_same(&state, listed) => Some(state),
        _ => None,
    }
}

/// Whether both are of one file, which can have changed in between.
pub(crate) fn is_same(state: &FileState, listed: &FileState) -> bool {
    state.identity() == listed.identity()
}

impl EntryKind {
    /// A link is not followed, because it can lead out of the run.
    pub(crate) fn of(path: &Path) -> io::Result<Self> {
        let metadata = fs::symlink_metadata(path)?;
        Ok(if metadata.is_file() {
            Self::File(FileState::of(&metadata))
        } else {
            Self::NoFile(describe(metadata.file_type()))
        })
    }
}

fn describe(kind: FileType) -> &'static str {
    if kind.is_dir() {
        "a directory"
    } else if kind.is_symlink() {
        "a symbolic link"
    } else {
        "a special file"
    }
}

impl Purpose {
    pub(crate) fn of(name: &str) -> Self {
        let lower = name.to_ascii_lowercase();
        let (finished, is_finished) = match lower.strip_suffix(".incomplete") {
            Some(finished) => (finished, false),
            None => (&*lower, true),
        };
        let is_settings = finished
            .strip_prefix("effective-session")
            .and_then(|rest| rest.strip_suffix(".toml"))
            .is_some_and(|rest| {
                let digits = rest.strip_prefix('-').unwrap_or(rest);
                digits.bytes().all(|byte| byte.is_ascii_digit())
            });
        if name == LOG_NAME {
            Self::Log
        } else if is_settings && is_finished {
            Self::Settings
        } else if is_settings {
            Self::UnfinishedSettings
        } else if lower.ends_with(".h5") || lower.ends_with(".hdf5") {
            Self::Recording
        } else {
            Self::Other
        }
    }
}
