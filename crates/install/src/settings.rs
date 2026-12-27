//! What an installation remembers besides its versions.

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    Channel, Error,
    disk::Disk,
    ownership::{exists, is_incomplete, read_text},
    shell::Block,
};

const FORMAT: u32 = 1;

/// An earlier release can be installed again, so it has to be able to read what a
/// later one wrote. That is why unknown entries are ignored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Settings {
    format: u32,
    /// The directory with the commands. Removing them later must find them, also
    /// if the environment has changed.
    pub commands: PathBuf,
    /// An interrupted move may have created new commands before reporting the old ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_commands: Option<PathBuf>,
    /// Where updates come from. `None` after the installation of a file.
    #[serde(default)]
    pub channel: Option<Channel>,
    /// Whether this computer records with cameras, so that every version needs a
    /// camera program.
    #[serde(default)]
    pub cameras: bool,
    #[serde(default)]
    pub shells: Vec<Block>,
}

impl Settings {
    pub fn new(commands: PathBuf) -> Self {
        Self {
            format: FORMAT,
            commands,
            previous_commands: None,
            channel: None,
            cameras: false,
            shells: Vec::new(),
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
        disk.replace_file(path, &bytes, is_settings, is_unfinished)
    }

    /// Refuses something of somebody else where settings are written.
    pub fn check(path: &Path) -> Result<(), Error> {
        let new = Disk::unfinished(path);
        if exists(&new) && !is_unfinished(&new) {
            return Err(Error::Unexpected(new));
        }
        Self::read(path).map(drop)
    }

    /// Removes the settings and what an interrupted change of them left.
    pub fn remove(disk: &Disk, path: &Path) -> Result<(), Error> {
        Self::remove_unfinished(disk, path)?;
        disk.remove(path, is_settings).map(drop)
    }

    pub fn remove_unfinished(disk: &Disk, path: &Path) -> Result<(), Error> {
        disk.remove(&Disk::unfinished(path), is_unfinished)
            .map(drop)
    }
}

/// Whether an installer wrote this file. Its permissions prove nothing, because it
/// was complete when it got its name.
fn is_settings(path: &Path) -> bool {
    matches!(Settings::read(path), Ok(Some(_)))
}

/// The same for the file that is not complete yet.
fn is_unfinished(path: &Path) -> bool {
    is_incomplete(path) || is_settings(path)
}
