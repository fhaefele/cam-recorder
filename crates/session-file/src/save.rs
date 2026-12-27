use std::{
    error::Error,
    fmt,
    fs::{self, File},
    io::{self, Read as _, Seek as _, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
    time::SystemTime,
};

use cam_recorder_config::{
    AppliedSession, ConfigError, DeclaredSession, LoadedSession, MAX_DOCUMENT_BYTES, Session,
};
use cam_recorder_model::CameraName;
use rustix::fs::{Access, OFlags, access};

use crate::{SessionFile, edit, rights::Rights};

/// The file has the applied settings.
#[derive(Debug)]
pub struct Saved {
    /// Replaces the [`SessionFile`] that was saved.
    pub file: SessionFile,
    /// The file is replaced, but could be the old one again after a power failure.
    pub not_synced: Option<NotSynced>,
}

#[derive(Debug)]
pub struct NotSynced {
    pub path: PathBuf,
    pub error: io::Error,
}

impl fmt::Display for NotSynced {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: the settings are saved, but the disk did not confirm it: {}. After a power \
             failure the file could be the old one again. Check it then, or use Export for a \
             second copy",
            self.path.display(),
            self.error
        )
    }
}

/// Nothing was saved, and the recorder did not change the file.
#[derive(Debug)]
pub struct SaveError {
    /// As the operator gave it.
    pub path: PathBuf,
    pub problem: SaveProblem,
}

#[derive(Debug)]
pub enum SaveProblem {
    /// The file was moved or removed. It is not created again, because somebody took
    /// it away on purpose.
    Gone,
    /// The path of the operator leads to this file now, or nowhere.
    OtherFile(Option<PathBuf>),
    /// Another program changed the file since it was read, or its rights just now.
    Changed,
    /// The file must not be written, although its directory would allow to replace it.
    ReadOnly,
    /// A new file could not have the owner, the group, the rights or the extended
    /// attributes of this one.
    Rights(io::Error),
    Read(io::Error),
    /// Often a full disk or a directory without the right to write.
    Write(io::Error),
    /// No session file can be as long as this one would be.
    TooLong,
    /// The new file was written, but could not be read again.
    ReadAgain(io::Error),
    /// The new file has a mistake.
    Unreadable(ConfigError),
    /// The new file would not give the applied settings.
    Differs,
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const FAULT: &str = "This is a fault of the recorder. Use Export";
        let (what, next) = match &self.problem {
            SaveProblem::Gone => (
                "the file is gone".to_owned(),
                "Put it back and save again, or use Export",
            ),
            SaveProblem::OtherFile(now) => (
                other_file(now.as_deref()),
                "Put the file or the link back and save again, or use Export",
            ),
            SaveProblem::Changed => (
                "another program changed the file or its rights".to_owned(),
                "Reload it, or undo that change and save again, or use Export",
            ),
            SaveProblem::ReadOnly => (
                "the recorder must not write the file".to_owned(),
                "Allow it and save again, or use Export",
            ),
            SaveProblem::Rights(error) => (
                format!("a new version could not keep the owner, rights and attributes: {error}"),
                "Use Export",
            ),
            SaveProblem::Read(error) => (
                format!("the file cannot be read: {error}"),
                "Correct that and save again, or use Export",
            ),
            SaveProblem::Write(error) => (
                format!("a new version cannot be written next to the file: {error}"),
                "Correct that and save again, or use Export",
            ),
            SaveProblem::TooLong => (
                format!(
                    "the file would have more than {} MiB",
                    MAX_DOCUMENT_BYTES / 1024 / 1024
                ),
                "Shorten its comments and reload it, or use Export",
            ),
            SaveProblem::ReadAgain(error) => (
                format!("the new version cannot be read again: {error}"),
                "Save again, or use Export",
            ),
            SaveProblem::Unreadable(error) => (
                format!("the new version would have a mistake: {error}"),
                FAULT,
            ),
            SaveProblem::Differs => (
                "the new version would not give the applied settings".to_owned(),
                FAULT,
            ),
        };
        write!(
            f,
            "{}: {what}. The recorder did not change the file. {next}",
            self.path.display()
        )
    }
}

impl Error for SaveError {}

/// What happened if the path of the operator does not lead to the file any more.
pub(crate) fn other_file(now: Option<&Path>) -> String {
    let where_to = match now {
        Some(path) => format!("but to {}", path.display()),
        None => "but nowhere".to_owned(),
    };
    format!(
        "this path does not lead to the file from the start of the session any more, {where_to}"
    )
}

impl SessionFile {
    /// Writes the applied settings to the file and returns its new state.
    ///
    /// `at` is the time for the comment about the last edit. A file that gives these
    /// settings already is not written.
    pub fn save(&self, applied: &AppliedSession, at: SystemTime) -> Result<Saved, SaveError> {
        self.save_then(applied, at, || ())
    }

    /// Saves and runs `before_replacing` just before the last look at the old file.
    pub(crate) fn save_then(
        &self,
        applied: &AppliedSession,
        at: SystemTime,
        before_replacing: impl FnOnce(),
    ) -> Result<Saved, SaveError> {
        self.replace(applied, at, before_replacing)
            .map_err(|problem| SaveError {
                path: self.loaded.opened.clone(),
                problem,
            })
    }

    fn replace(
        &self,
        applied: &AppliedSession,
        at: SystemTime,
        before_replacing: impl FnOnce(),
    ) -> Result<Saved, SaveProblem> {
        let path = self.path();
        let old = self.unchanged()?;
        if self.has(applied) {
            return Ok(Saved {
                file: self.clone(),
                not_synced: None,
            });
        }
        let cameras = |session: &Session| -> Vec<CameraName> {
            session.settings().cameras.keys().copied().collect()
        };
        if cameras(self.session()) != cameras(applied) {
            return Err(SaveProblem::Differs);
        }
        let rights = self.writable(&old)?;
        // A session file is UTF-8, or it could not have been read.
        let source = String::from_utf8_lossy(&self.loaded.source);
        let text = edit::updated(&source, self.session(), applied, at);
        if text.len() > MAX_DOCUMENT_BYTES {
            return Err(SaveProblem::TooLong);
        }

        let directory = path.parent().unwrap_or(Path::new("/"));
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let mut new = tempfile::Builder::new()
            .prefix(&format!(".{name}."))
            .suffix(".tmp")
            // Its own way to create a file adds the temporary name to every error.
            .make_in(directory, |path| {
                let mut options = File::options();
                options.read(true).write(true).create_new(true);
                options.mode(0o600).open(path)
            })
            .map_err(SaveProblem::Write)?;
        rights.give_to(new.as_file()).map_err(SaveProblem::Rights)?;
        new.write_all(text.as_bytes())
            .and_then(|()| new.as_file().sync_all())
            .map_err(SaveProblem::Write)?;
        let written = read_again(new.as_file_mut())?;
        // The session keeps the recording directory that it found at the start, also if
        // a link leads to another one now.
        let session = DeclaredSession::parse(&written)
            .and_then(|declared| declared.with_directory(self.session().directory()))
            .map_err(SaveProblem::Unreadable)?;
        if written != text.as_bytes() || !session.has_same_settings(applied) {
            return Err(SaveProblem::Differs);
        }

        before_replacing();
        if self.writable(&self.unchanged()?)? != rights {
            return Err(SaveProblem::Changed);
        }
        new.persist(path)
            .map_err(|error| SaveProblem::Write(error.error))?;
        let synced = File::open(directory).and_then(|directory| directory.sync_all());
        let loaded = LoadedSession {
            path: path.to_owned(),
            opened: self.loaded.opened.clone(),
            source: written,
            session,
        };
        Ok(Saved {
            file: loaded.into(),
            not_synced: synced.err().map(|error| NotSynced {
                path: self.loaded.opened.clone(),
                error,
            }),
        })
    }

    /// Whether the path of the operator still leads to the file.
    pub(crate) fn check_path(&self) -> Result<(), SaveProblem> {
        let opened = &self.loaded.opened;
        match fs::canonicalize(opened) {
            Ok(now) if now == self.path() => Ok(()),
            Ok(now) => Err(SaveProblem::OtherFile(Some(now))),
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(SaveProblem::Read(error)),
            Err(_) if opened != self.path() && fs::symlink_metadata(self.path()).is_ok() => {
                Err(SaveProblem::OtherFile(None))
            }
            Err(_) => Err(SaveProblem::Gone),
        }
    }

    /// Opens the file if it still has the content that was read.
    fn unchanged(&self) -> Result<File, SaveProblem> {
        let path = self.path();
        self.check_path()?;
        // Opening a pipe would wait for its writer.
        let flags = (OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY).bits();
        let file = File::options()
            .read(true)
            .custom_flags(flags as i32)
            .open(path)
            .map_err(unreadable)?;
        let metadata = file.metadata().map_err(unreadable)?;
        if !metadata.is_file() || metadata.len() != self.loaded.source.len() as u64 {
            return Err(SaveProblem::Changed);
        }
        let mut content = Vec::with_capacity(self.loaded.source.len());
        (&file)
            .take(self.loaded.source.len() as u64 + 1)
            .read_to_end(&mut content)
            .map_err(unreadable)?;
        if content == self.loaded.source {
            Ok(file)
        } else {
            Err(SaveProblem::Changed)
        }
    }

    /// The rights of the file if it may be written.
    fn writable(&self, file: &File) -> Result<Rights, SaveProblem> {
        let rights = Rights::of(file).map_err(unreadable)?;
        if rights.is_read_only() || access(self.path(), Access::WRITE_OK).is_err() {
            Err(SaveProblem::ReadOnly)
        } else {
            Ok(rights)
        }
    }
}

fn unreadable(error: io::Error) -> SaveProblem {
    match error.kind() {
        io::ErrorKind::NotFound => SaveProblem::Gone,
        _ => SaveProblem::Read(error),
    }
}

/// The content of the new file as the system gives it back.
pub(crate) fn read_again(file: &mut File) -> Result<Vec<u8>, SaveProblem> {
    let mut content = Vec::new();
    file.rewind()
        .and_then(|()| file.read_to_end(&mut content))
        .map_err(SaveProblem::ReadAgain)?;
    Ok(content)
}
