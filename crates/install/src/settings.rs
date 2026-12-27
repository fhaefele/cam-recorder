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
        disk.replace_file(path, &bytes, is_own, is_own)
    }

    /// Refuses something of somebody else where settings are written.
    pub fn check(path: &Path) -> Result<(), Error> {
        let new = Disk::unfinished(path);
        if exists(&new) && !is_own(&new) {
            return Err(Error::Unexpected(new));
        }
        Self::read(path).map(drop)
    }

    /// Removes the settings and what an interrupted change of them left.
    pub fn remove(disk: &Disk, path: &Path) -> Result<(), Error> {
        disk.remove(&Disk::unfinished(path), is_own)?;
        disk.remove(path, is_own).map(drop)
    }
}

/// Whether this installer wrote a file with one of these names.
fn is_own(path: &Path) -> bool {
    is_incomplete(path) || matches!(Settings::read(path), Ok(Some(_)))
}
