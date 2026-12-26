//! What an installation remembers besides its versions.

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    Error,
    disk::{CopyError, Disk},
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
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Error::disk("read", path, error)),
        };
        let damaged = |problem: String| Error::Settings {
            path: path.to_owned(),
            problem,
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
        let new = Self::unfinished(path);
        disk.remove_file(&new)?;
        disk.write_new(&new, &mut bytes.as_slice(), false)
            .map_err(|error| match error {
                CopyError::Disk(error) => error,
                CopyError::Source(error) => Error::disk("write", &new, error),
            })?;
        disk.rename(&new, path)?;
        disk.sync_directory(path.parent().unwrap_or(path))
    }

    /// The name that the file has until it is complete.
    pub fn unfinished(path: &Path) -> PathBuf {
        path.with_extension("json.new")
    }
}
