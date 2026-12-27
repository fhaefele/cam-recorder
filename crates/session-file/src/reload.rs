use std::{
    error::Error,
    fmt,
    path::{Path, PathBuf},
};

use cam_recorder_config::{AppliedSession, LoadError, Session};
use cam_recorder_model::CameraName;

use crate::{SaveProblem, SessionFile, save::other_file};

/// The file cannot give new settings for the running session.
#[derive(Debug)]
pub enum ReloadError {
    Load(LoadError),
    /// The path of the operator leads to another file now, or nowhere.
    OtherFile {
        opened: PathBuf,
        now: Option<PathBuf>,
    },
    FixedSettings {
        path: PathBuf,
        /// The keys of settings that are fixed while the session runs.
        keys: Vec<String>,
        added: Vec<CameraName>,
        removed: Vec<CameraName>,
    },
}

impl fmt::Display for ReloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (what, next) = match self {
            Self::Load(error) => (
                error.to_string(),
                "Correct that and reload again, or use Export to keep the settings",
            ),
            Self::OtherFile { opened, now } => (
                format!("{}: {}", opened.display(), other_file(now.as_deref())),
                "Put the file or the link back and reload again, or start a new session",
            ),
            Self::FixedSettings {
                path,
                keys,
                added,
                removed,
            } => {
                let added = added.iter().map(|name| format!("{name} was added"));
                let removed = removed.iter().map(|name| format!("{name} was removed"));
                let changes: Vec<String> =
                    added.chain(removed).chain(keys.iter().cloned()).collect();
                (
                    format!(
                        "{}: the file changes what stays fixed while a session runs: {}",
                        path.display(),
                        changes.join(", ")
                    ),
                    "Undo that in the file and reload again, or start a new session with it",
                )
            }
        };
        write!(f, "{what}. No setting was changed. {next}")
    }
}

impl Error for ReloadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            // The message already contains the one of the error itself.
            Self::Load(error) => error.source(),
            Self::OtherFile { .. } | Self::FixedSettings { .. } => None,
        }
    }
}

impl SessionFile {
    /// Reads the file again. Neither this value nor the cameras change.
    ///
    /// The session keeps the recording directory that it found at the start, unless the
    /// file names another one.
    pub fn reload(&self) -> Result<Self, ReloadError> {
        let now = self.read_again()?;
        match fixed_changes(self.path(), self.session(), now.session()) {
            None => Ok(now),
            Some(error) => Err(error),
        }
    }

    /// After an uncertain save, adopt the original file only if it gives all
    /// the applied settings, including a pulse width rounded by the board.
    pub fn confirm_save(&self, applied: &AppliedSession) -> Option<Self> {
        self.read_again().ok().filter(|now| now.has(applied))
    }

    fn read_again(&self) -> Result<Self, ReloadError> {
        let other_file = |now| ReloadError::OtherFile {
            opened: self.loaded.opened.clone(),
            now,
        };
        // The other file can have mistakes, which are not the reason.
        if let Err(SaveProblem::OtherFile(now)) = self.check_path() {
            return Err(other_file(now));
        }
        let now: Self = self.loaded.load_again().map_err(ReloadError::Load)?.into();
        if now.path() != self.path() {
            return Err(other_file(Some(now.loaded.path)));
        }
        Ok(now)
    }
}

fn fixed_changes(path: &Path, before: &Session, after: &Session) -> Option<ReloadError> {
    let missing = |from: &Session, other: &Session| -> Vec<CameraName> {
        let other = &other.settings().cameras;
        let names = from.settings().cameras.keys().copied();
        names.filter(|name| !other.contains_key(name)).collect()
    };
    let (added, removed) = (missing(after, before), missing(before, after));
    let (before, after) = (before.tables(), after.tables());
    // Both have the same keys but for those of added and removed cameras.
    let mut keys = Vec::new();
    for (table, values) in &before {
        let Some(others) = after.get(table) else {
            continue;
        };
        for (key, value) in values {
            if !is_tunable(table, key) && others.get(key) != Some(value) {
                keys.push(format!("{table}.{key}"));
            }
        }
    }
    let is_same = keys.is_empty() && added.is_empty() && removed.is_empty();
    (!is_same).then(|| ReloadError::FixedSettings {
        path: path.to_owned(),
        keys,
        added,
        removed,
    })
}

fn is_tunable(table: &str, key: &str) -> bool {
    match table {
        "camera" => true,
        "hardware" => key == "frame_rate_hz",
        "recording" => matches!(key, "pre_trigger_frames" | "post_trigger_frames"),
        _ => table.parse::<CameraName>().is_ok() && key != "hardware_id",
    }
}
