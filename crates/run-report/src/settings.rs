//! The files with the settings that the session applied.

use crate::{
    directory::{FileState, open_listed},
    history::History,
    logged_settings::SettingsRevision,
    problems::{Problems, Severity, shortened},
};
use cam_recorder_config::{DeclaredSession, MAX_DOCUMENT_BYTES};
use serde_json::{Map, Value};
use std::{
    io::{self, Read},
    path::Path,
};

/// Whether a settings file holds what the session applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingsState {
    /// It holds the settings that the log has for this revision.
    AsApplied(u64),
    /// It holds other settings than those of this revision.
    Changed(u64),
    /// The log is known to its end and does not mention it.
    NotInLog,
    /// The session ended before a request was possible, so nothing used it.
    NeverUsed,
    /// The log does not tell what must be in it.
    Unexplained,
    /// It is damaged, or the system did not let it be read.
    Unreadable(String),
    /// This system has other absolute paths than the one of the recorder, and
    /// the path is part of the hash.
    ForeignPath,
}

impl SettingsState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AsApplied(_) => "as-applied",
            Self::Changed(_) => "changed",
            Self::NotInLog => "not-in-log",
            Self::NeverUsed => "never-used",
            Self::Unexplained => "unexplained",
            Self::Unreadable(_) => "unreadable",
            Self::ForeignPath => "unchecked",
        }
    }

    pub(crate) fn of(path: &Path, listed: &FileState, name: &str, history: &History) -> Self {
        let Some(&revision) = history.saved_settings.get(name) else {
            return if !history.is_whole() {
                Self::Unexplained
            } else if history.has_started() {
                Self::NotInLog
            } else {
                Self::NeverUsed
            };
        };
        let applied = history.settings.revision(revision);
        match (Saved::read(path, listed), applied) {
            (Err(problem), _) => Self::Unreadable(shortened(problem)),
            (Ok(None), _) => Self::ForeignPath,
            (Ok(_), None) => Self::Unexplained,
            (Ok(Some(saved)), Some(applied)) if saved.are(applied) => Self::AsApplied(revision),
            (Ok(_), Some(_)) => Self::Changed(revision),
        }
    }

    pub(crate) fn report(&self, name: &str, problems: &mut Problems) {
        let (severity, sentence) = match self {
            Self::AsApplied(_) => return,
            Self::Changed(revision) => (
                Severity::Error,
                format!(
                    "{name} does not hold the settings that the log has for revision {revision}"
                ),
            ),
            // The recorder saves them before it applies them, which can fail.
            Self::NotInLog => (
                Severity::Warning,
                format!("The log does not say that the settings in {name} were applied"),
            ),
            Self::NeverUsed => (
                Severity::Note,
                format!("The session ended before it used the settings in {name}"),
            ),
            Self::Unexplained => (
                Severity::Warning,
                format!("The log does not tell which settings {name} must hold"),
            ),
            // The recordings are compared with the log all the same.
            Self::ForeignPath => (
                Severity::Note,
                format!("{name} has a path of another system and was not compared with the log"),
            ),
            Self::Unreadable(problem) => (
                Severity::Error,
                format!("{name} cannot be checked: {problem}"),
            ),
        };
        problems.add(severity, sentence);
    }
}

/// The settings in a file. They do not depend on how they are written.
struct Saved {
    sha256: String,
    settings: Map<String, Value>,
}

impl Saved {
    /// Nothing if the recording directory is a path of another system.
    fn read(path: &Path, listed: &FileState) -> Result<Option<Self>, String> {
        let content = read(path, listed).map_err(|error| error.to_string())?;
        let declared = DeclaredSession::parse(&content).map_err(|error| error.to_string())?;
        // A saved file has the absolute path of the recordings. It only counts
        // as text here and need not exist.
        let directory = declared.directory().to_owned();
        if directory.has_root() && !directory.is_absolute() {
            return Ok(None);
        }
        let session = declared
            .with_directory(&directory)
            .map_err(|error| error.to_string())?;
        let settings = serde_json::from_str(session.canonical_json());
        Ok(Some(Self {
            sha256: session.sha256().to_owned(),
            settings: settings.map_err(|error| error.to_string())?,
        }))
    }

    /// The log has the settings themselves and their hash.
    fn are(&self, logged: &SettingsRevision) -> bool {
        logged.sha256.as_ref() == Some(&self.sha256) && !logged.is_other_than(&self.settings)
    }
}

fn read(path: &Path, listed: &FileState) -> io::Result<Vec<u8>> {
    let mut content = Vec::new();
    open_listed(path, listed)?
        .take(MAX_DOCUMENT_BYTES as u64 + 1)
        .read_to_end(&mut content)?;
    if content.len() > MAX_DOCUMENT_BYTES {
        return Err(io::Error::other("the file is too large for a session file"));
    }
    Ok(content)
}
