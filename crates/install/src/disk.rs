//! Every change of the disk, one step at a time.

use std::{
    fmt,
    fs::{self, File, OpenOptions, Permissions},
    io::{self, ErrorKind, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::Error;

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

/// The permissions of a file that everybody may read, and of a program.
pub(crate) const PLAIN: u32 = 0o644;
pub(crate) const PROGRAM: u32 = 0o755;

/// A file whose lock ends with this value. Closing the file alone is not enough
/// while a process that another thread is starting right now still has a copy of
/// the handle.
pub(crate) struct HeldLock(pub File);

impl Drop for HeldLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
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
        let parent = path.parent().filter(|parent| *parent != Path::new(""));
        if path.is_dir() {
            // An installer that was killed may have created it without syncing.
            return match parent.map_or(Ok(()), |parent| self.sync_directory(parent)) {
                // No installer can have created something there, or the file system
                // has no such thing, as some that are mounted when they are used.
                Err(Error::Disk { source, .. })
                    if matches!(
                        source.kind(),
                        ErrorKind::PermissionDenied
                            | ErrorKind::InvalidInput
                            | ErrorKind::Unsupported
                    ) =>
                {
                    Ok(())
                }
                result => result,
            };
        }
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

    /// Opens the file that is locked while the installation changes.
    pub fn open_lock(&self, path: &Path) -> Result<File, Error> {
        let mut options = OpenOptions::new();
        options.write(true);
        if path.symlink_metadata().is_ok() {
            return options
                .open(path)
                .map_err(|source| Error::disk("open", path, source));
        }
        self.step(Step::CreateFile, path, || {
            options.create(true).truncate(false).open(path)
        })
    }

    /// Writes a new file and syncs it.
    pub fn write_new(
        &self,
        path: &Path,
        source: &mut impl Read,
        mode: u32,
    ) -> Result<(), CopyError> {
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

    /// Writes a small file that is complete at every moment, whether it is new or
    /// takes the place of another one. Its permissions stay.
    pub fn replace_file(&self, path: &Path, content: &[u8]) -> Result<(), Error> {
        let mode = path
            .metadata()
            .map_or(PLAIN, |found| found.permissions().mode() & 0o7777);
        let new = Self::unfinished(path);
        self.remove_file(&new)?;
        self.write_new(&new, &mut &*content, mode)
            .map_err(|error| match error {
                CopyError::Disk(error) => error,
                CopyError::Source(error) => Error::disk("write", &new, error),
            })
            .and_then(|()| self.rename(&new, path))
            .inspect_err(|_| {
                let _ = self.remove_file(&new);
            })?;
        self.sync_directory(path.parent().unwrap_or(path))
    }

    /// The name that a file has until it is complete.
    pub fn unfinished(path: &Path) -> PathBuf {
        let mut name = path.file_name().unwrap_or_default().to_owned();
        name.push(".cam-recorder-new");
        path.with_file_name(name)
    }

    pub fn sync_directory(&self, path: &Path) -> Result<(), Error> {
        self.step(Step::SyncDirectory, path, || File::open(path)?.sync_all())
    }

    /// Creates a link that must not exist yet.
    pub fn create_link(&self, target: &Path, link: &Path) -> Result<(), Error> {
        self.step(Step::CreateLink, link, || symlink(target, link))
    }

    /// Lets `link` lead to `target` in one step, whatever it was before. Until
    /// then the new link has the name `unfinished`.
    pub fn replace_link(&self, target: &Path, link: &Path, unfinished: &Path) -> Result<(), Error> {
        self.remove_file(unfinished)?;
        self.create_link(target, unfinished)?;
        self.rename(unfinished, link).inspect_err(|_| {
            let _ = self.remove_file(unfinished);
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
