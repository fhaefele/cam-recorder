//! Every change of the disk, one step at a time.

use std::{
    ffi::OsStr,
    fmt,
    fs::{self, File, OpenOptions, Permissions},
    io::{self, ErrorKind, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{Error, manifest::is_release_name};

/// A change of the disk that is about to happen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    CreateDirectory,
    CreateFile,
    Write,
    SyncFile,
    SyncDirectory,
    CreateLink,
    Rename,
    Remove,
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::CreateDirectory => "create the directory",
            Self::CreateFile => "create",
            Self::Write => "write",
            Self::SyncFile | Self::SyncDirectory => "sync",
            Self::CreateLink => "create the symbolic link",
            Self::Rename => "put in place",
            Self::Remove => "remove",
        })
    }
}

/// The links in the directories that the installer creates.
pub(crate) const PROGRAMS: &str = "programs";
pub(crate) const PREVIOUS: &str = "previous";
const OWN_LINKS: [&str; 2] = [PROGRAMS, PREVIOUS];

const UNFINISHED: &str = ".cam-recorder-new";

/// Whether [`Disk::replace_link`] uses this name until the link is in place.
pub(crate) fn is_unfinished(name: &str) -> bool {
    name.starts_with(".cam-recorder") && name.ends_with(UNFINISHED)
}

/// Runs before each [`Step`] with the path that it changes. An error takes the
/// place of the change. Tests fail a step or end the process there.
pub(crate) type Gate = Arc<dyn Fn(Step, &Path) -> io::Result<()> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct Disk {
    gate: Gate,
}

impl Default for Disk {
    fn default() -> Self {
        Self::new(Arc::new(|_, _| Ok(())))
    }
}

impl Disk {
    pub fn new(gate: Gate) -> Self {
        Self { gate }
    }

    fn step<T>(
        &self,
        step: Step,
        path: &Path,
        change: impl FnOnce() -> io::Result<T>,
    ) -> Result<T, Error> {
        (self.gate)(step, path)
            .and_then(|()| change())
            .map_err(|source| {
                let source = match source.kind() {
                    kind @ (ErrorKind::Unsupported | ErrorKind::PermissionDenied)
                        if step == Step::CreateLink =>
                    {
                        let reason = "the directory is not writable or its file system has no \
                                      symbolic links";
                        io::Error::new(kind, format!("{source}, {reason}"))
                    }
                    _ => source,
                };
                Error::disk(step.to_string(), path, source)
            })
    }

    /// Creates a directory that must not exist yet.
    pub fn create_directory(&self, path: &Path) -> Result<(), Error> {
        self.step(Step::CreateDirectory, path, || fs::create_dir(path))
    }

    /// Creates a directory and those above it, so that they survive a power
    /// failure.
    pub fn create_directories(&self, path: &Path) -> Result<(), Error> {
        if path.is_dir() {
            return Ok(());
        }
        let parent = path.parent().filter(|parent| *parent != Path::new(""));
        if let Some(parent) = parent {
            self.create_directories(parent)?;
        }
        match self.create_directory(path) {
            // Another installation was faster.
            Err(_) if path.is_dir() => {}
            result => result?,
        }
        parent.map_or(Ok(()), |parent| self.sync_directory(parent))
    }

    /// Writes a new file and syncs it.
    pub fn write_new(
        &self,
        path: &Path,
        source: &mut impl Read,
        executable: bool,
    ) -> Result<(), CopyError> {
        let mode = if executable { 0o755 } else { 0o644 };
        let mut file = self.step(Step::CreateFile, path, || {
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(path)?;
            // Independent of the umask.
            file.set_permissions(Permissions::from_mode(mode))?;
            Ok(file)
        })?;
        let mut buffer = vec![0; 1 << 20];
        loop {
            let count = match source.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(CopyError::Source(error)),
            };
            self.step(Step::Write, path, || file.write_all(&buffer[..count]))?;
        }
        self.step(Step::SyncFile, path, || file.sync_all())?;
        Ok(())
    }

    pub fn sync_directory(&self, path: &Path) -> Result<(), Error> {
        self.step(Step::SyncDirectory, path, || File::open(path)?.sync_all())
    }

    /// Creates a link that must not exist yet.
    pub fn create_link(&self, target: &Path, link: &Path) -> Result<(), Error> {
        self.step(Step::CreateLink, link, || symlink(target, link))
    }

    /// Lets `link` lead to `target` in one step, whatever it was before.
    pub fn replace_link(&self, target: &Path, link: &Path) -> Result<(), Error> {
        let mut name = OsStr::new(".").to_owned();
        name.push(link.file_name().unwrap_or_default());
        name.push(UNFINISHED);
        let new = link.with_file_name(name);
        self.remove_file(&new)?;
        self.create_link(target, &new)?;
        self.rename(&new, link).inspect_err(|_| {
            let _ = self.remove_file(&new);
        })
    }

    pub fn rename(&self, from: &Path, to: &Path) -> Result<(), Error> {
        self.step(Step::Rename, to, || fs::rename(from, to))
    }

    /// Removes a file or link if it exists.
    pub fn remove_file(&self, path: &Path) -> Result<(), Error> {
        if path.symlink_metadata().is_err() {
            return Ok(());
        }
        self.step(Step::Remove, path, || fs::remove_file(path))
    }

    /// Removes a directory with the files and links that the installer creates.
    ///
    /// Everything else stays, for example a recording that somebody put there.
    /// Returns the path if the directory is therefore still there.
    pub fn remove_own(&self, directory: &Path) -> Result<Option<PathBuf>, Error> {
        let read = |source| Error::disk("read", directory, source);
        let entries = match directory.symlink_metadata() {
            Ok(found) if found.is_dir() => fs::read_dir(directory).map_err(read)?,
            Ok(_) => return Ok(Some(directory.to_owned())),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(read(error)),
        };
        for entry in entries {
            let entry = entry.map_err(read)?;
            let kind = entry.file_type().map_err(read)?;
            let name = entry.file_name();
            let is_own = if kind.is_symlink() {
                OWN_LINKS.iter().any(|own| name == *own)
            } else {
                kind.is_file() && name.to_str().is_some_and(is_release_name)
            };
            if is_own {
                self.remove_file(&entry.path())?;
            }
        }
        self.remove_empty(directory)
    }

    /// Removes a directory unless it still contains something. Then its path is
    /// returned.
    pub fn remove_empty(&self, directory: &Path) -> Result<Option<PathBuf>, Error> {
        let mut is_kept = false;
        self.step(Step::Remove, directory, || {
            match fs::remove_dir(directory) {
                Err(error) if error.kind() == ErrorKind::DirectoryNotEmpty => {
                    is_kept = true;
                    Ok(())
                }
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                result => result,
            }
        })?;
        Ok(is_kept.then(|| directory.to_owned()))
    }
}

/// Why a file could not be copied.
pub(crate) enum CopyError {
    Source(io::Error),
    Disk(Error),
}

impl From<Error> for CopyError {
    fn from(error: Error) -> Self {
        Self::Disk(error)
    }
}
