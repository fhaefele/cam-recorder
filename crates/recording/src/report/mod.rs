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
        Self {
            path: full(path),
            opened: Recording::open(path),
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

/// Links are followed so that the report names the file that was read. The
/// Windows form of such a path starts with `\\?\`, which few programs accept.
fn full(path: &Path) -> PathBuf {
    let full = if cfg!(windows) {
        std::path::absolute(path)
    } else {
        path.canonicalize().or_else(|_| std::path::absolute(path))
    };
    full.unwrap_or_else(|_| path.to_owned())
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
