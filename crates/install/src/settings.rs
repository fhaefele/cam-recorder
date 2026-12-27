//! What an installation remembers besides its versions.

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    Error,
    disk::{CopyError, Disk},
    ownership::{exists, is_incomplete, read_text},
};

const FORMAT: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    format: u32,
    /// The directory with the commands. Removing them later must find them, also
    /// if the environment has changed.
    pub commands: PathBuf,
}

impl Settings {
    pub fn new(commands: PathBuf) -> Self {
        Self {
            format: FORMAT,
            commands,
        }
    }

    /// `None` before the first installation.
    pub fn read(path: &Path) -> Result<Option<Self>, Error> {
        let damaged = |problem: String| Error::Settings {
            path: path.to_owned(),
            problem,
        };
        let bytes = match read_text(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(damaged(error.to_string())),
        };
        let settings: Self =
            serde_json::from_slice(&bytes).map_err(|error| damaged(error.to_string()))?;
        if settings.format == FORMAT {
            Ok(Some(settings))
        } else {
            Err(damaged(format!("it has format {}", settings.format)))
        }
    }

    pub fn write(&self, disk: &Disk, path: &Path) -> Result<(), Error> {
        // Fails only for a path that is not UTF-8.
        let bytes = serde_json::to_vec_pretty(self).map_err(|error| Error::Settings {
            path: path.to_owned(),
            problem: format!("{}: {error}", self.commands.display()),
        })?;
        let new = unfinished(path);
        if !disk.remove(&new, is_own)? {
            return Err(Error::Unexpected(new));
        }
        disk.write_new(&new, &mut bytes.as_slice(), false)
            .map_err(|error| match error {
                CopyError::Disk(error) => error,
                CopyError::Source(error) => Error::disk("write", &new, error),
            })?;
        disk.replace(&new, path, is_own)?;
        disk.sync_directory(path.parent().unwrap_or(path))
    }

    /// Refuses something of somebody else where settings are written.
    pub fn check(path: &Path) -> Result<(), Error> {
        let new = unfinished(path);
        if exists(&new) && !is_own(&new) {
            return Err(Error::Unexpected(new));
        }
        Self::read(path).map(drop)
    }

    /// Removes the settings and what an interrupted change of them left.
    pub fn remove(disk: &Disk, path: &Path) -> Result<(), Error> {
        disk.remove(&unfinished(path), is_own)?;
        disk.remove(path, is_own).map(drop)
    }
}

/// The name that the file has until it is complete.
fn unfinished(path: &Path) -> PathBuf {
    path.with_extension("json.new")
}

/// Whether this installer wrote a file with one of these names.
fn is_own(path: &Path) -> bool {
    is_incomplete(path) || matches!(Settings::read(path), Ok(Some(_)))
}
