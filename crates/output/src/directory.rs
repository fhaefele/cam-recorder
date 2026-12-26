//! Directories that are used through an open handle instead of their path.

use std::{
    ffi::{CString, OsStr, OsString},
    fs::File,
    io,
    os::{
        fd::{AsFd, AsRawFd as _, OwnedFd},
        unix::ffi::OsStrExt as _,
    },
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use rustix::{
    fs::{self, Access, AtFlags, CWD, Dir, FileType, Mode, OFlags, Stat},
    io::{Errno, retry_on_intr},
};

/// A system call that is about to change the disk, to open something new or to
/// try a name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    CreateDirectory,
    OpenDirectory,
    TryName,
    CreateFile,
    Write,
    SyncFile,
    Link,
    SyncDirectory,
    RemoveFile,
    RemoveDirectory,
}

/// Runs before each [`Step`] with the name it applies to. An error takes the
/// place of the system call.
///
/// The recorder passes [`open_gate`]. Tests fail a step, change the disk behind
/// the recorder's back or end the process there.
pub(crate) type Gate = Arc<dyn Fn(Step, &OsStr) -> io::Result<()> + Send + Sync>;

pub(crate) fn open_gate() -> Gate {
    Arc::new(|_, _| Ok(()))
}

/// Something that this process created and could not remove.
#[derive(Debug)]
pub(crate) struct Leftover {
    pub path: PathBuf,
    pub source: io::Error,
}

/// A file or directory that could not be created and what remains of the
/// attempt.
#[derive(Debug)]
pub(crate) struct NotCreated {
    pub source: io::Error,
    pub leftover: Option<Leftover>,
}

impl From<io::Error> for NotCreated {
    fn from(source: io::Error) -> Self {
        Self {
            source,
            leftover: None,
        }
    }
}

/// Tells files and directories apart that exist at the same time. An open
/// handle keeps the system from giving the identity to another file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
}

impl From<Stat> for Identity {
    fn from(stat: Stat) -> Self {
        Self {
            device: stat.st_dev,
            inode: stat.st_ino,
        }
    }
}

fn identity(handle: impl AsFd) -> io::Result<Identity> {
    Ok(fs::fstat(handle)?.into())
}

/// Recognizes a file that is not open any more. Whoever changes or replaces the
/// file also changes the time in here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Fingerprint {
    identity: Identity,
    size: i64,
    changed: (i64, i64),
}

impl From<Stat> for Fingerprint {
    fn from(stat: Stat) -> Self {
        Self {
            size: stat.st_size,
            changed: (stat.st_ctime, stat.st_ctime_nsec as i64),
            identity: stat.into(),
        }
    }
}

pub(crate) fn fingerprint(file: &File) -> io::Result<Fingerprint> {
    Ok(fs::fstat(file)?.into())
}

/// What a name in the run directory leads to, compared with the file that this
/// process created.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameState {
    /// The file of this process.
    ThisFile,
    Missing,
    /// Something of another program, which the recorder leaves alone.
    OtherFile,
    /// The system could not tell.
    Unknown,
}

pub(crate) struct Directory {
    handle: File,
    identity: Identity,
    /// Where the directory was opened. Only for messages.
    path: PathBuf,
    gate: Gate,
}

impl Directory {
    /// Opens the directory at the absolute `path` or, if it does not exist, the
    /// closest one above it. Also returns the names that are missing below.
    ///
    /// Each component is opened in the one before it and must not be a link.
    pub fn open_nearest(path: &Path, gate: &Gate) -> io::Result<(Self, Vec<OsString>)> {
        const WALK: OFlags = OFlags::PATH
            .union(OFlags::DIRECTORY)
            .union(OFlags::NOFOLLOW)
            .union(OFlags::CLOEXEC);
        let mut names = names_of(path)?.into_iter();
        let mut reached = PathBuf::from("/");
        // Unlike a handle for reading, this one needs no permission to list the
        // directories on the way.
        let mut directory = open_at(CWD, reached.as_os_str(), WALK)?;
        let mut missing = Vec::new();
        for name in names.by_ref() {
            match open_at(&directory, &name, WALK) {
                Ok(next) => {
                    directory = next;
                    reached.push(name);
                }
                Err(Errno::NOENT) => {
                    missing.push(name);
                    break;
                }
                Err(error) => {
                    return Err(explain(&directory, &name, &reached.join(&name), error));
                }
            }
        }
        missing.extend(names);
        for name in &missing {
            // The names are only used once the directories are created, but one
            // that the file system cannot store is known now.
            if let Err(error @ Errno::NAMETOOLONG) =
                fs::statat(&directory, name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW)
            {
                return Err(io::Error::from(error));
            }
        }
        let handle = open_at(&directory, OsStr::new("."), READ_DIRECTORY).map_err(|error| {
            let error = io::Error::from(error);
            io::Error::new(error.kind(), format!("{}: {error}", reached.display()))
        })?;
        Ok((Self::new(handle, reached, gate)?, missing))
    }

    fn new(handle: OwnedFd, path: PathBuf, gate: &Gate) -> io::Result<Self> {
        Ok(Self {
            identity: identity(&handle)?,
            handle: handle.into(),
            path,
            gate: Arc::clone(gate),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn pass(&self, step: Step, name: &OsStr) -> io::Result<()> {
        (self.gate)(step, name)
    }

    /// Opens the directory `name` after creating it if necessary. Another
    /// recorder may create it at the same time.
    pub fn open_or_create_directory(&self, name: &OsStr) -> io::Result<Self> {
        self.pass(Step::CreateDirectory, name)?;
        match fs::mkdirat(&self.handle, name, DIRECTORY_MODE) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
        self.sync()?;
        self.open_directory(name)
    }

    fn open_directory(&self, name: &OsStr) -> io::Result<Self> {
        self.pass(Step::OpenDirectory, name)?;
        let path = self.path.join(name);
        let handle = open_at(&self.handle, name, READ_DIRECTORY)
            .map_err(|error| explain(&self.handle, name, &path, error))?;
        Self::new(handle, path, &self.gate)
    }

    /// Creates the directory `name`, which must not exist.
    pub fn create_directory(&self, name: &OsStr, mode: Mode) -> Result<Self, NotCreated> {
        self.pass(Step::CreateDirectory, name)?;
        fs::mkdirat(&self.handle, name, mode).map_err(io::Error::from)?;
        let created = self.lookup(name);
        let opened = self.open_directory(name).and_then(|directory| {
            if matches!(created, Ok(Some(created)) if created == directory.identity) {
                Ok(directory)
            } else {
                Err(replaced("the new directory"))
            }
        });
        opened.map_err(|source| {
            let removed = match created {
                Ok(Some(created)) => self.remove_directory_entry(name, created),
                Ok(None) => Err(replaced("the new directory")),
                Err(error) => Err(error),
            };
            NotCreated {
                source,
                leftover: removed.err().map(|source| Leftover {
                    path: self.path.join(name),
                    source,
                }),
            }
        })
    }

    /// Removes the empty directory `child`, which this process created in here.
    /// Succeeds also if somebody else removed it.
    pub fn remove_directory(&self, child: &Self) -> Result<(), Leftover> {
        let name = child.path.file_name().unwrap_or_default();
        let Err(source) = self.remove_directory_entry(name, child.identity) else {
            return Ok(());
        };
        match child.location() {
            Some(path) => Err(Leftover { path, source }),
            None if child.is_deleted() => Ok(()),
            None => Err(Leftover {
                path: child.path.clone(),
                source,
            }),
        }
    }

    fn remove_directory_entry(&self, name: &OsStr, expected: Identity) -> io::Result<()> {
        if self.lookup(name)? != Some(expected) {
            return Err(replaced("the directory"));
        }
        self.pass(Step::RemoveDirectory, name)?;
        Ok(fs::unlinkat(&self.handle, name, AtFlags::REMOVEDIR)?)
    }

    /// Creates the file `name`, which must not exist, not even as a link, and
    /// makes its name survive a power failure.
    pub fn create_file(&self, name: &str, access: OFlags) -> Result<File, NotCreated> {
        self.pass(Step::CreateFile, OsStr::new(name))?;
        let flags = access | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file = retry_on_intr(|| fs::openat(&self.handle, name, flags, FILE_MODE))
            .map_err(io::Error::from)?
            .into();
        match self.sync() {
            Ok(()) => Ok(file),
            Err(source) => Err(NotCreated {
                source,
                leftover: self.discard_file(name, &file),
            }),
        }
    }

    /// Opens `file` once more, by its name `name` in here.
    pub fn reopen_file(&self, name: &str, file: &File) -> io::Result<File> {
        // Something else can have the name by now, and opening a pipe waits.
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let opened = open_at(&self.handle, OsStr::new(name), flags)?;
        if identity(&opened)? == identity(file)? {
            Ok(opened.into())
        } else {
            Err(replaced(name))
        }
    }

    /// Writes to a file that this process created in here.
    pub fn write(&self, name: &str, mut file: &File, content: &[u8]) -> io::Result<()> {
        self.pass(Step::Write, OsStr::new(name))?;
        io::Write::write_all(&mut file, content)
    }

    pub fn sync_file(&self, name: &str, file: &File) -> io::Result<()> {
        self.pass(Step::SyncFile, OsStr::new(name))?;
        file.sync_all()
    }

    /// Gives an open file the additional name `name`, which must not exist.
    ///
    /// The handle decides which file it is, so another file under its first
    /// name cannot be linked by mistake.
    pub fn link(&self, file: &File, name: &str) -> io::Result<()> {
        self.pass(Step::Link, OsStr::new(name))
            .and_then(|()| {
                fs::linkat(
                    CWD,
                    handle_path(file),
                    &self.handle,
                    name,
                    AtFlags::SYMLINK_FOLLOW,
                )
                .map_err(io::Error::from)
            })
            .map_err(|error| match Errno::from_io_error(&error) {
                Some(Errno::PERM | Errno::OPNOTSUPP | Errno::NOSYS | Errno::MLINK) => {
                    io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!(
                            "the file system does not support hard links, which keep \
                             a recording from replacing another file ({error})"
                        ),
                    )
                }
                _ => error,
            })
    }

    /// Makes the names in this directory survive a power failure.
    pub fn sync(&self) -> io::Result<()> {
        self.pass(
            Step::SyncDirectory,
            self.path.file_name().unwrap_or_default(),
        )?;
        self.handle.sync_all()
    }

    /// Removes `name` if it still leads to `file`. Succeeds also if the name is
    /// gone.
    pub fn remove_file(&self, name: &str, file: &File) -> io::Result<()> {
        self.remove_checked(name, |found| Ok(Identity::from(found) == identity(file)?))
    }

    /// Like [`remove_file`](Self::remove_file), but only while the name `kept`
    /// leads to the file as well.
    pub fn remove_second_name(&self, name: &str, kept: &str, file: &File) -> io::Result<()> {
        self.remove_checked(name, |found| {
            if self.state_of(kept, file) != NameState::ThisFile {
                return Err(replaced(kept));
            }
            Ok(Identity::from(found) == identity(file)?)
        })
    }

    /// Like [`remove_file`](Self::remove_file) for a file that was closed.
    ///
    /// A network file system keeps a file whose name is removed while it is
    /// open under a hidden name, and with it the directory.
    pub fn remove_closed_file(&self, name: &str, expected: Fingerprint) -> io::Result<()> {
        self.remove_checked(name, |found| Ok(Fingerprint::from(found) == expected))
    }

    fn remove_checked(
        &self,
        name: &str,
        is_expected: impl FnOnce(Stat) -> io::Result<bool>,
    ) -> io::Result<()> {
        if self.stat(OsStr::new(name))?.is_none() {
            return Ok(());
        }
        self.pass(Step::RemoveFile, OsStr::new(name))?;
        // The check comes last, because nothing protects the name after it.
        match self.stat(OsStr::new(name))? {
            None => Ok(()),
            Some(found) if is_expected(found)? => {
                Ok(fs::unlinkat(&self.handle, name, AtFlags::empty())?)
            }
            Some(_) => Err(replaced(name)),
        }
    }

    /// Removes a file of a failed attempt. Returns it if it may still be there.
    pub fn discard_file(&self, name: &str, file: &File) -> Option<Leftover> {
        let source = self.remove_file(name, file).err()?;
        matches!(
            self.state_of(name, file),
            NameState::ThisFile | NameState::Unknown
        )
        .then(|| Leftover {
            path: self.current_path().join(name),
            source,
        })
    }

    /// Whether files can be created and removed in here, as far as the system
    /// tells without trying it.
    pub fn check_writable(&self) -> io::Result<()> {
        if self.is_deleted() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "the directory was deleted",
            ));
        }
        let access = Access::WRITE_OK | Access::EXEC_OK;
        Ok(fs::accessat(&self.handle, ".", access, AtFlags::EACCESS)?)
    }

    /// Fails if the file system cannot store the name. Nothing is created.
    pub fn check_name(&self, name: &str) -> io::Result<()> {
        self.pass(Step::TryName, OsStr::new(name))?;
        self.lookup(OsStr::new(name)).map(drop)
    }

    /// Whether the name is taken, also by a link that leads nowhere.
    pub fn is_taken(&self, name: &str) -> io::Result<bool> {
        Ok(self.lookup(OsStr::new(name))?.is_some())
    }

    pub fn state_of(&self, name: &str, file: &File) -> NameState {
        match (self.lookup(OsStr::new(name)), identity(file)) {
            (Ok(None), _) => NameState::Missing,
            (Ok(Some(found)), Ok(own)) if found == own => NameState::ThisFile,
            (Ok(Some(_)), Ok(_)) => NameState::OtherFile,
            (Err(_), _) | (_, Err(_)) => NameState::Unknown,
        }
    }

    fn lookup(&self, name: &OsStr) -> io::Result<Option<Identity>> {
        Ok(self.stat(name)?.map(Identity::from))
    }

    fn stat(&self, name: &OsStr) -> io::Result<Option<Stat>> {
        match fs::statat(&self.handle, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(stat)),
            Err(Errno::NOENT) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub fn names(&self) -> io::Result<Vec<OsString>> {
        let mut names = Vec::new();
        for entry in Dir::read_from(&self.handle)? {
            let name = entry?.file_name().to_bytes().to_owned();
            if name != b"." && name != b".." {
                names.push(OsStr::from_bytes(&name).to_owned());
            }
        }
        Ok(names)
    }

    /// Whether the path still leads here without any link.
    pub fn is_at_its_path(&self) -> bool {
        Self::open_nearest(&self.path, &self.gate)
            .is_ok_and(|(found, missing)| missing.is_empty() && found.identity == self.identity)
    }

    /// Where the directory is now, if the system knows a path to it.
    pub fn location(&self) -> Option<PathBuf> {
        location(&self.handle)
    }

    /// Where the directory is now or, if the system does not know, where it
    /// was opened.
    pub fn current_path(&self) -> PathBuf {
        self.location().unwrap_or_else(|| self.path.clone())
    }

    fn is_deleted(&self) -> bool {
        // The name of a directory that exists can end in the same words.
        self.location().is_none()
            && fs::readlink(handle_path(&self.handle), Vec::new())
                .is_ok_and(|path| path.to_bytes().ends_with(DELETED))
    }
}

/// Rights of new directories and files, limited by the umask of the operator.
pub(crate) const DIRECTORY_MODE: Mode = Mode::RWXU.union(Mode::RWXG).union(Mode::RWXO);
const FILE_MODE: Mode = Mode::from_raw_mode(0o666);

const READ_DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// A path that leads to an open file or directory of this process, whatever
/// happened to its names.
pub(crate) fn handle_path(handle: &File) -> PathBuf {
    format!("/proc/self/fd/{}", handle.as_raw_fd()).into()
}

/// What the system appends to the path of an open file after the name that it
/// was opened by is gone.
const DELETED: &[u8] = b" (deleted)";

/// The path of an open file or directory now. `None` if the system knows none,
/// which does not mean that it has no name.
///
/// A path through a directory that this process may no longer enter counts,
/// because the system follows every move of an open file.
pub(crate) fn location(handle: &File) -> Option<PathBuf> {
    let text: CString = fs::readlink(handle_path(handle), Vec::new()).ok()?;
    let path = PathBuf::from(OsStr::from_bytes(text.as_bytes()));
    let leads_here = match fs::lstat(&path) {
        Ok(found) => Identity::from(found) == identity(handle).ok()?,
        Err(error) => error == Errno::ACCESS && !text.as_bytes().ends_with(DELETED),
    };
    leads_here.then_some(path)
}

/// How many names the file has.
pub(crate) fn link_count(file: &File) -> io::Result<u64> {
    Ok(fs::fstat(file)?.st_nlink)
}

pub(crate) fn replaced(what: &str) -> io::Error {
    io::Error::other(format!("{what} was moved or replaced by another program"))
}

fn open_at(directory: impl AsFd, name: &OsStr, flags: OFlags) -> Result<OwnedFd, Errno> {
    retry_on_intr(|| fs::openat(&directory, name, flags, Mode::empty()))
}

/// Names the component of a path that could not be opened as a directory.
fn explain(directory: impl AsFd, name: &OsStr, path: &Path, error: Errno) -> io::Error {
    let path = path.display();
    if matches!(error, Errno::NOTDIR | Errno::LOOP) {
        let is_link = fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|found| FileType::from_raw_mode(found.st_mode) == FileType::Symlink);
        let problem = if is_link {
            "is a symbolic link that was not there before"
        } else {
            "is not a directory"
        };
        return io::Error::new(io::ErrorKind::NotADirectory, format!("{path} {problem}"));
    }
    let error = io::Error::from(error);
    io::Error::new(error.kind(), format!("{path}: {error}"))
}

fn names_of(path: &Path) -> io::Result<Vec<OsString>> {
    let mut components = path.components();
    if components.next() == Some(Component::RootDir) {
        components
            .map(|component| match component {
                Component::Normal(name) => Some(name.to_owned()),
                _ => None,
            })
            .collect()
    } else {
        None
    }
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the path must be absolute and free of ..",
        )
    })
}
