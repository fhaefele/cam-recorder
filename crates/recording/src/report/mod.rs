//! What `inspect` says about a file.

mod json;
mod text;

pub use json::document;
pub use text::safe;

use crate::{Counts, Object, OpenError, Recording};
use std::path::{Path, PathBuf};

/// The result of looking at a file, also if it is no recording.
pub struct Report {
    path: PathBuf,
    opened: Result<Recording, OpenError>,
}

impl Report {
    pub fn new(path: &Path) -> Self {
        // Links are followed only once, so that the report names the file that was
        // read.
        let resolved = path.canonicalize();
        Self {
            path: shown(path, resolved.as_deref().ok()),
            opened: match resolved {
                Ok(resolved) => Recording::open_resolved(path, &resolved),
                Err(error) => Err(error.into()),
            },
        }
    }

    pub fn has_errors(&self) -> bool {
        self.opened.as_ref().map_or(true, |recording| {
            recording.findings().errors().next().is_some()
        })
    }

    /// One JSON object. `command` adds the outcome of the command at its end.
    pub fn json(&self, command: &impl serde::Serialize) -> String {
        json::of_file(self, command)
    }

    /// Lines to read in a terminal. Control characters are escaped.
    pub fn text(&self) -> String {
        text::lines(self).join("\n") + "\n"
    }

    fn errors(&self) -> Vec<String> {
        match &self.opened {
            Ok(recording) => recording
                .findings()
                .errors()
                .map(ToString::to_string)
                .collect(),
            Err(error) => vec![format!("{}: {error}", self.path.display())],
        }
    }

    fn warnings(&self) -> Vec<String> {
        match &self.opened {
            Ok(recording) => recording
                .findings()
                .notes()
                .map(ToString::to_string)
                .collect(),
            Err(_) => Vec::new(),
        }
    }
}

/// The Windows form of a path without links starts with `\\?\`, which few
/// programs accept.
fn shown(path: &Path, resolved: Option<&Path>) -> PathBuf {
    match resolved {
        Some(resolved) if !cfg!(windows) => resolved.to_owned(),
        _ => std::path::absolute(path).unwrap_or_else(|_| path.to_owned()),
    }
}

fn count_values(entries: &[Object], name: &str) -> Counts {
    let mut counts = Counts::new();
    for entry in entries {
        let value = match entry.get(name) {
            None => "unknown".into(),
            Some(serde_json::Value::String(text)) => text.clone(),
            Some(value) => value.to_string(),
        };
        *counts.entry(value).or_default() += 1;
    }
    counts
}
