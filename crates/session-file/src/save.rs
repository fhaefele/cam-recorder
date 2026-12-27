use std::{
    error::Error,
    fmt,
    fs::{self, File, Metadata, Permissions},
    io::{self, Read as _, Write as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _, fchown},
    path::{Path, PathBuf},
    time::SystemTime,
};

use cam_recorder_config::{AppliedSession, LoadError};
use rustix::fs::{Access, OFlags, access};

use crate::{SessionFile, edit};

/// The extended attribute in which Linux keeps the rights of further users.
const ACCESS_LIST: &str = "system.posix_acl_access";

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
    /// A new file could not have the owner, the group or the rights of this one.
    Rights(io::Error),
    Read(io::Error),
    /// Often a full disk or a directory without the right to write.
    Write(io::Error),
    /// The new file could not be read as a session.
    Unreadable(LoadError),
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
                    "a new file cannot have the same owner and rights: {error}"
                )
            }
            SaveProblem::Read(error) => error.fmt(f),
            SaveProblem::Write(error) => write!(f, "cannot write a new file: {error}"),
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
        let (old, metadata) = self.unchanged()?;
        if self.session().canonical_json() == applied.canonical_json() {
            return Ok(Saved {
                file: self.clone(),
                not_synced: None,
            });
        }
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
        copy_rights(&old, &metadata, new.as_file()).map_err(SaveProblem::Rights)?;
        new.write_all(text.as_bytes())
            .and_then(|()| new.as_file().sync_all())
            .map_err(SaveProblem::Write)?;

        // A file next to the old one finds the same recording directory.
        let mut loaded = cam_recorder_config::load(new.path()).map_err(SaveProblem::Unreadable)?;
        if loaded.source != text.as_bytes()
            || loaded.session.canonical_json() != applied.canonical_json()
        {
            return Err(SaveProblem::Differs);
        }
        loaded.path = path.to_owned();

        before_replacing();
        let (_, now) = self.unchanged()?;
        let rights = |file: &Metadata| (file.uid(), file.gid(), file.mode());
        if rights(&now) != rights(&metadata) {
            return Err(SaveProblem::Changed);
        }
        new.persist(path)
            .map_err(|error| SaveProblem::Write(error.error))?;
        let synced = File::open(directory).and_then(|directory| directory.sync_all());
        Ok(Saved {
            file: loaded.into(),
            not_synced: synced.err(),
        })
    }

    /// Opens the file if it still has the content that was read and may be written.
    fn unchanged(&self) -> Result<(File, Metadata), SaveProblem> {
        let path = self.path();
        let failed = |error: io::Error| match error.kind() {
            io::ErrorKind::NotFound => SaveProblem::Gone,
            _ => SaveProblem::Read(error),
        };
        // A directory that became a link leads to another file.
        if fs::canonicalize(path).map_err(failed)? != path {
            return Err(SaveProblem::Changed);
        }
        // Opening a pipe would wait for its writer.
        let flags = (OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY).bits();
        let file = File::options()
            .read(true)
            .custom_flags(flags as i32)
            .open(path)
            .map_err(failed)?;
        let metadata = file.metadata().map_err(failed)?;
        if !metadata.is_file() || metadata.len() != self.loaded.source.len() as u64 {
            return Err(SaveProblem::Changed);
        }
        let mut content = Vec::with_capacity(self.loaded.source.len());
        (&file)
            .take(self.loaded.source.len() as u64 + 1)
            .read_to_end(&mut content)
            .map_err(failed)?;
        if content != self.loaded.source {
            Err(SaveProblem::Changed)
        } else if metadata.mode() & 0o222 == 0 || access(path, Access::WRITE_OK).is_err() {
            Err(SaveProblem::ReadOnly)
        } else {
            Ok((file, metadata))
        }
    }
}

/// Gives the new file the owner, group and rights of the old one.
fn copy_rights(old: &File, metadata: &Metadata, new: &File) -> io::Result<()> {
    let created = new.metadata()?;
    if (created.uid(), created.gid()) != (metadata.uid(), metadata.gid()) {
        fchown(new, Some(metadata.uid()), Some(metadata.gid()))?;
    }
    // Setting the mode last also corrects what a default of the directory gave.
    copy_access_list(old, new)?;
    new.set_permissions(Permissions::from_mode(metadata.mode() & 0o7777))
}

/// Copies the rights of further users, or takes away those that the directory gave.
fn copy_access_list(old: &File, new: &File) -> io::Result<()> {
    use rustix::{
        fs::{XattrFlags, fgetxattr, fremovexattr, fsetxattr},
        io::Errno,
    };
    let mut list = vec![0; 64 * 1024];
    match fgetxattr(old, ACCESS_LIST, &mut list) {
        Ok(length) => Ok(fsetxattr(
            new,
            ACCESS_LIST,
            &list[..length],
            XattrFlags::empty(),
        )?),
        Err(Errno::NODATA) => match fremovexattr(new, ACCESS_LIST) {
            Ok(()) | Err(Errno::NODATA | Errno::NOTSUP) => Ok(()),
            Err(error) => Err(error.into()),
        },
        // The file system has no such lists.
        Err(Errno::NOTSUP) => Ok(()),
        Err(error) => Err(error.into()),
    }
}
