use std::{
    error::Error,
    fmt,
    fs::{self, File},
    io::{self, Read as _, Seek as _, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
    time::SystemTime,
};

use cam_recorder_config::{AppliedSession, ConfigError, DeclaredSession, LoadedSession};
use rustix::fs::{Access, OFlags, access};

use crate::{SessionFile, edit, rights::Rights};

/// The file has the applied settings.
#[derive(Debug)]
pub struct Saved {
    /// Replaces the [`SessionFile`] that was saved.
    pub file: SessionFile,
    /// The file is replaced, but could be the old one again after a power failure.
    pub not_synced: Option<io::Error>,
}

/// Nothing was saved, and the file is as it was before.
#[derive(Debug)]
pub struct SaveError {
    pub path: PathBuf,
    pub problem: SaveProblem,
}

#[derive(Debug)]
pub enum SaveProblem {
    /// The file was moved or removed. It is not created again, because somebody took
    /// it away on purpose.
    Gone,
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
    /// The new file was written, but could not be read again.
    ReadAgain(io::Error),
    /// The new file has a mistake.
    Unreadable(ConfigError),
    /// The new file would not give the applied settings.
    Differs,
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: ", self.path.display())?;
        match &self.problem {
            SaveProblem::Gone => f.write_str("the file is gone, use Export instead"),
            SaveProblem::Changed => {
                f.write_str("the file was changed by another program, reload it first")
            }
            SaveProblem::ReadOnly => f.write_str("the file is read-only"),
            SaveProblem::Rights(error) => {
                write!(
                    f,
                    "a new file cannot have the same owner, rights and attributes: {error}"
                )
            }
            SaveProblem::Read(error) => error.fmt(f),
            SaveProblem::Write(error) => write!(f, "cannot write a new file: {error}"),
            SaveProblem::ReadAgain(error) => write!(f, "cannot read the new file again: {error}"),
            SaveProblem::Unreadable(error) => write!(f, "the new file has a mistake: {error}"),
            SaveProblem::Differs => f.write_str("the new file would not give the applied settings"),
        }
    }
}

impl Error for SaveError {}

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
                path: self.path().to_owned(),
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
        if self.session().canonical_json() == applied.canonical_json() {
            return Ok(Saved {
                file: self.clone(),
                not_synced: None,
            });
        }
        let rights = self.writable(&old)?;
        // A session file is UTF-8, or it could not have been read.
        let source = String::from_utf8_lossy(&self.loaded.source);
        let text = edit::updated(&source, self.session(), applied, at);

        let directory = path.parent().unwrap_or(Path::new("/"));
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let mut new = tempfile::Builder::new()
            .prefix(&format!(".{name}."))
            .suffix(".tmp")
            .tempfile_in(directory)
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
        if written != text.as_bytes() || session.canonical_json() != applied.canonical_json() {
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
            source: written,
            session,
        };
        Ok(Saved {
            file: Self {
                loaded,
                opened: self.opened.clone(),
            },
            not_synced: synced.err(),
        })
    }

    /// Opens the file if it still has the content that was read.
    fn unchanged(&self) -> Result<File, SaveProblem> {
        let path = self.path();
        // A directory that became a link leads to another file.
        if fs::canonicalize(path).map_err(unreadable)? != path {
            return Err(SaveProblem::Changed);
        }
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
