use std::{collections::BTreeSet, error::Error, fmt, fs, path::PathBuf};

use cam_recorder_config::{DeclaredSession, LoadError, Session, Tables};
use cam_recorder_model::CameraName;

use crate::SessionFile;

/// The file cannot give new settings for the running session.
#[derive(Debug)]
pub enum ReloadError {
    Load(LoadError),
    /// The link that the session was started with leads to this file now.
    OtherFile(PathBuf),
    /// The file changes settings that are fixed while the session runs, with these keys.
    FixedSettings(Vec<String>),
}

impl fmt::Display for ReloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Load(error) => error.fmt(f),
            Self::OtherFile(path) => write!(
                f,
                "the link to the session file leads to another file now: {}. Start a new \
                 session to use it",
                path.display()
            ),
            Self::FixedSettings(keys) => write!(
                f,
                "the file changes settings that stay fixed while the session runs: {}. Start a \
                 new session to use them",
                keys.join(", ")
            ),
        }
    }
}

impl Error for ReloadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            // The message already contains the one of the error itself.
            Self::Load(error) => error.source(),
            Self::OtherFile(_) | Self::FixedSettings(_) => None,
        }
    }
}

impl SessionFile {
    /// Reads the file again. Neither this value nor the cameras change.
    ///
    /// The session keeps the recording directory that it found at the start, unless the
    /// file names another one. A link to that directory can lead elsewhere by now.
    pub fn reload(&self) -> Result<Self, ReloadError> {
        // The other file can have mistakes, which are not the reason.
        if let Ok(path) = fs::canonicalize(&self.opened)
            && path != self.path()
        {
            return Err(ReloadError::OtherFile(path));
        }
        let mut now = Self::read(&self.opened).map_err(ReloadError::Load)?;
        if now.path() != self.path() {
            return Err(ReloadError::OtherFile(now.loaded.path));
        }
        let declared = |file: &Self| DeclaredSession::parse(&file.loaded.source).ok();
        if let (Some(before), Some(after)) = (declared(self), declared(&now))
            && before.directory() == after.directory()
            && let Ok(session) = after.with_directory(self.session().directory())
        {
            now.loaded.session = session;
        }
        let changed = fixed_changes(self.session(), now.session());
        if changed.is_empty() {
            Ok(now)
        } else {
            Err(ReloadError::FixedSettings(changed))
        }
    }
}

fn fixed_changes(before: &Session, after: &Session) -> Vec<String> {
    let keys = |tables: &Tables| -> BTreeSet<(&'static str, &'static str)> {
        let keys = |(table, values): (&&'static str, &std::collections::BTreeMap<_, _>)| {
            let table = *table;
            values
                .keys()
                .map(move |key| (table, *key))
                .collect::<Vec<_>>()
        };
        tables.iter().flat_map(keys).collect()
    };
    let (before, after) = (before.tables(), after.tables());
    let value = |tables: &Tables, table: &str, key: &str| tables.get(table)?.get(key).cloned();
    keys(&before)
        .union(&keys(&after))
        .filter(|(table, key)| !is_tunable(table, key))
        .filter(|(table, key)| value(&before, table, key) != value(&after, table, key))
        .map(|(table, key)| format!("{table}.{key}"))
        .collect()
}

fn is_tunable(table: &str, key: &str) -> bool {
    match table {
        "camera" => true,
        "hardware" => key == "frame_rate_hz",
        "recording" => matches!(key, "pre_trigger_frames" | "post_trigger_frames"),
        _ => table.parse::<CameraName>().is_ok() && key != "hardware_id",
    }
}
