//! Every change of the disk, one step at a time.

use std::{
    fmt,
    fs::{self, DirBuilder, File, OpenOptions, Permissions},
    io::{self, ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    Error,
    manifest::{FileRecord, Measured},
    ownership::{INCOMPLETE, exists, is_empty, is_file_with, is_incomplete, is_link_to, read_text},
};

/// A change of the disk that is about to happen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    CreateDirectory,
    CreateFile,
    Write,
    SyncFile,
    /// Gives a complete file its final permissions.
    Complete,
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
            Self::Complete => "set the permissions of",
            Self::CreateLink => "create the symbolic link",
            Self::Rename => "put in place",
            Self::Remove => "remove",
        })
    }
}

/// The permissions of a file that everybody may read, and of a program.
pub(crate) const PLAIN: u32 = 0o644;
pub(crate) const PROGRAM: u32 = 0o755;

/// How often the lock is looked for if it comes and goes in the meantime.
const LOCK_ATTEMPTS: usize = 100;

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

    /// The same, and only this user can read it or write to it.
    pub fn create_private_directory(&self, path: &Path) -> Result<(), Error> {
        self.step(Step::CreateDirectory, path, || {
            DirBuilder::new().mode(0o700).create(path)
        })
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

    /// Opens the file that is locked while the installation changes, or creates it. It
    /// is always empty. Another installation can create or remove it at any moment.
    pub fn open_lock(&self, path: &Path) -> Result<File, Error> {
        let failed = |source| Error::disk("open", path, source);
        for _ in 0..LOCK_ATTEMPTS {
            let found = match path.symlink_metadata() {
                Ok(found) => found,
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    let created =
                        self.step(Step::CreateFile, path, || {
                            match OpenOptions::new().write(true).create_new(true).open(path) {
                                Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(None),
                                result => result.map(Some),
                            }
                        })?;
                    match created {
                        Some(file) => return Ok(file),
                        None => continue,
                    }
                }
                Err(error) => return Err(failed(error)),
            };
            // Before it is opened, because that alone can already affect a pipe or a
            // device.
            if !is_empty(&found) {
                return Err(Error::Unexpected(path.to_owned()));
            }
            let file = OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path);
            let file = match file {
                Ok(file) => file,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(failed(error)),
            };
            // It can have been replaced since.
            return if is_empty(&file.metadata().map_err(failed)?) {
                Ok(file)
            } else {
                Err(Error::Unexpected(path.to_owned()))
            };
        }
        Err(Error::Busy(path.parent().unwrap_or(path).to_owned()))
    }

    /// Writes a new file and syncs it. Until it is complete and has the content that
    /// `record` describes, its permissions say that it is not.
    pub fn write_new(
        &self,
        path: &Path,
        source: impl Read,
        record: &FileRecord,
        mode: u32,
    ) -> Result<(), CopyError> {
        let mut file = self.step(Step::CreateFile, path, || {
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(INCOMPLETE)
                .open(path)?;
            // Independent of the umask.
            file.set_permissions(Permissions::from_mode(INCOMPLETE))?;
            Ok(file)
        })?;
        // One byte more shows that the source is too long.
        let mut source = Measured::new(source.take(record.size.saturating_add(1)));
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
        if source.finish() != *record {
            return Err(CopyError::Changed);
        }
        // First the content, because a power failure could keep the permissions
        // without it.
        self.step(Step::SyncFile, path, || file.sync_all())?;
        self.step(Step::Complete, path, || {
            file.set_permissions(Permissions::from_mode(mode))
        })?;
        self.step(Step::SyncFile, path, || file.sync_all())?;
        Ok(())
    }

    /// The same for a text that is known.
    pub fn write_text(&self, path: &Path, text: &[u8], mode: u32) -> Result<(), Error> {
        let record = FileRecord::of_bytes(text);
        self.write_new(path, text, &record, mode)
            .map_err(|error| match error {
                CopyError::Disk(error) => error,
                CopyError::Source(error) => Error::disk("write", path, error),
                CopyError::Changed => unreachable!("the text is its own source"),
            })
    }

    /// Writes a small file that is complete at every moment, whether it is new or
    /// takes the place of another one. Its permissions stay. Refuses to replace a
    /// file that is not `is_own`, or an unfinished one that is not `is_remnant`.
    pub fn replace_file(
        &self,
        path: &Path,
        content: &[u8],
        is_own: impl Fn(&Path) -> bool,
        is_remnant: impl Fn(&Path) -> bool,
    ) -> Result<(), Error> {
        let mode = path
            .metadata()
            .map_or(PLAIN, |found| found.permissions().mode() & 0o7777);
        let new = Self::unfinished(path);
        // One that was only not put in place yet has the same content.
        let is_remnant = |path: &Path| {
            is_incomplete(path)
                || is_remnant(path)
                || read_text(path).is_ok_and(|found| found == content)
        };
        if !self.remove(&new, is_remnant)? {
            return Err(Error::Unexpected(new));
        }
        self.write_text(&new, content, mode)
            .and_then(|()| {
                let written = FileRecord::of_bytes(content);
                self.replace(&new, path, |new| is_file_with(new, &written), is_own)
            })
            .inspect_err(|_| {
                let _ = self.remove(&new, is_remnant);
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

    /// Lets `link` lead to `target` in one step. Until then the new link has the
    /// name `unfinished`. Refuses to replace something that is not `is_own`.
    pub fn replace_link(
        &self,
        target: &Path,
        link: &Path,
        unfinished: &Path,
        is_own: impl Fn(&Path) -> bool,
    ) -> Result<(), Error> {
        if !self.remove(unfinished, &is_own)? {
            return Err(Error::Unexpected(unfinished.to_owned()));
        }
        self.create_link(target, unfinished)?;
        let is_new = |path: &Path| is_link_to(path, |found| found == target);
        self.replace(unfinished, link, is_new, &is_own)
            .inspect_err(|_| {
                let _ = self.remove(unfinished, &is_own);
            })
    }

    /// Gives a directory a name that is free.
    pub fn rename(&self, from: &Path, to: &Path) -> Result<(), Error> {
        self.step(Step::Rename, to, || fs::rename(from, to))
    }

    /// Puts a file or link in the place of another one, but only if it still
    /// `is_new` and the other one `is_own`.
    pub fn replace(
        &self,
        from: &Path,
        to: &Path,
        is_new: impl Fn(&Path) -> bool,
        is_own: impl Fn(&Path) -> bool,
    ) -> Result<(), Error> {
        let foreign = self.step(Step::Rename, to, || {
            if !is_new(from) {
                return Ok(Some(from));
            }
            if exists(to) && !is_own(to) {
                return Ok(Some(to));
            }
            fs::rename(from, to).map(|()| None)
        })?;
        foreign.map_or(Ok(()), |path| Err(Error::Unexpected(path.to_owned())))
    }

    /// Removes a file or link, but only if it is `is_own` right before that.
    /// Returns whether nothing has the name any more.
    pub fn remove(&self, path: &Path, is_own: impl Fn(&Path) -> bool) -> Result<bool, Error> {
        let missing = || match path.symlink_metadata() {
            Ok(_) => Ok(false),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error),
        };
        if missing().map_err(|error| Error::disk("examine", path, error))? {
            return Ok(true);
        }
        self.step(Step::Remove, path, || {
            if is_own(path) {
                fs::remove_file(path)?;
            }
            missing()
        })
    }

    /// Removes a directory with everything in it, but only if it is `is_own` right
    /// before that. The file `last` proves that, so it stays until the end.
    pub fn remove_tree(
        &self,
        directory: &Path,
        last: &str,
        is_own: impl Fn(&Path) -> bool,
    ) -> Result<(), Error> {
        let is_removed = self.step(Step::Remove, directory, || {
            if !is_own(directory) {
                return Ok(false);
            }
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                if entry.file_name() == last {
                    continue;
                }
                if entry.file_type()?.is_dir() {
                    fs::remove_dir_all(entry.path())?;
                } else {
                    fs::remove_file(entry.path())?;
                }
            }
            fs::remove_dir_all(directory).map(|()| true)
        })?;
        if is_removed {
            Ok(())
        } else {
            Err(Error::Unexpected(directory.to_owned()))
        }
    }

    /// Removes a directory unless it still contains something. Returns whether it
    /// is gone.
    pub fn remove_empty(&self, directory: &Path) -> Result<bool, Error> {
        self.step(Step::Remove, directory, || {
            match fs::remove_dir(directory) {
                Err(error) if error.kind() == ErrorKind::DirectoryNotEmpty => Ok(false),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(true),
                result => result.map(|()| true),
            }
        })
    }
}

/// Why a file could not be copied.
pub(crate) enum CopyError {
    Source(io::Error),
    Disk(Error),
    /// It does not have the content that it should have.
    Changed,
}

impl From<Error> for CopyError {
    fn from(error: Error) -> Self {
        Self::Disk(error)
    }
}
