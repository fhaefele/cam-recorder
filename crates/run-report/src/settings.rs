//! The files with the settings that the session applied.

use crate::{
    Excerpt,
    directory::{FileState, open_listed},
    history::History,
    problems::{Problems, Severity, shortened},
};
use cam_recorder_config::{DeclaredSession, MAX_DOCUMENT_BYTES};
use std::{
    io::{self, Read},
    path::Path,
};

/// Whether a settings file holds what the session applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingsState {
    /// It has the hash that the log gives for this revision.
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
            } else if history.has_started() || !history.requests.is_empty() {
                Self::NotInLog
            } else {
                Self::NeverUsed
            };
        };
        let applied = history.revisions.get(&revision);
        match (sha256(path, listed), applied) {
            (Err(problem), _) => Self::Unreadable(shortened(problem)),
            (Ok(None), _) => Self::ForeignPath,
            (Ok(_), None) => Self::Unexplained,
            (Ok(Some(found)), Some(applied)) if Excerpt::new(&found) == applied.sha256 => {
                Self::AsApplied(revision)
            }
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

/// The hash of the settings, which does not depend on how they are written.
/// Nothing if the recording directory is a path of another system.
fn sha256(path: &Path, listed: &FileState) -> Result<Option<String>, String> {
    let content = read(path, listed).map_err(|error| error.to_string())?;
    let declared = DeclaredSession::parse(&content).map_err(|error| error.to_string())?;
    // A saved file has the absolute path of the recordings. It only counts as
    // text here and need not exist.
    let directory = declared.directory().to_owned();
    if directory.has_root() && !directory.is_absolute() {
        return Ok(None);
    }
    let session = declared.with_directory(&directory);
    session
        .map(|session| Some(session.sha256().to_owned()))
        .map_err(|error| error.to_string())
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
