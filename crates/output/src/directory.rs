//! Directories that are used through an open handle instead of their path.

use std::{
    ffi::{CString, OsStr, OsString},
    fmt,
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
    /// Looks at what a name leads to.
    Examine,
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

/// What a failed attempt left behind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Retained {
    At(PathBuf),
    /// Another program moved it or gave it a second name, or the system gives
    /// no path for the directory that it is in.
    Unknown,
}

impl fmt::Display for Retained {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::At(path) => path.display().fmt(f),
            Self::Unknown => f.write_str("a file or directory whose path is not known"),
        }
    }
}

/// Follows a message with what the attempt left behind.
pub(crate) fn write_retained(f: &mut fmt::Formatter<'_>, retained: &[Retained]) -> fmt::Result {
    retained
        .iter()
        .try_for_each(|retained| write!(f, ". Still there: {retained}"))
}

/// What remains of an attempt and why.
#[derive(Debug)]
pub(crate) struct Leftover {
    pub retained: Retained,
    pub source: io::Error,
}

pub(crate) fn what_remains(leftovers: Vec<Leftover>) -> Vec<Retained> {
    leftovers
        .into_iter()
        .map(|leftover| leftover.retained)
        .collect()
}

/// A file or directory that could not be created and what remains of the
/// attempt.
#[derive(Debug)]
pub(crate) struct NotCreated {
    pub source: io::Error,
    pub leftovers: Vec<Leftover>,
}

impl From<io::Error> for NotCreated {
    fn from(source: io::Error) -> Self {
        Self {
            source,
            leftovers: Vec::new(),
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

/// Says what it means if a file system has no hard links.
fn explain_link(source: io::Error) -> io::Error {
    match Errno::from_io_error(&source) {
        Some(Errno::PERM | Errno::OPNOTSUPP | Errno::NOSYS | Errno::MLINK) => io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "the file system does not support hard links, which keep a recording from \
                 replacing another file ({source})"
            ),
        ),
        _ => source,
    }
}

/// Why [`Directory::remove_second_name`] kept the name.
pub(crate) enum NotRemoved {
    /// The other name does not lead to the file.
    LastName(io::Error),
    Failed(io::Error),
}

impl From<io::Error> for NotRemoved {
    fn from(source: io::Error) -> Self {
        Self::Failed(source)
    }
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

/// The closest existing directory of a path.
pub(crate) struct Nearest {
    pub directory: Directory,
    /// The names below it that do not exist.
    pub missing: Vec<OsString>,
    /// The directories that lead to it, from the root on.
    pub above: Vec<Above>,
}

pub(crate) struct Above {
    handle: OwnedFd,
    path: PathBuf,
    /// `None` if the system does not tell.
    pub device: Option<u64>,
}

impl Nearest {
    /// Makes the way to the directory survive a power failure and finds out
    /// whether new names in it do.
    ///
    /// An earlier run may have created a part of it and have failed or been
    /// killed before that was synced. Leaves out other disks, see
    /// [`on_same_device`].
    pub fn sync(&self) -> io::Result<()> {
        let devices: Vec<_> = self.above.iter().map(|above| above.device).collect();
        let count = on_same_device(&devices, self.directory.identity.device);
        let nearest_first = self.above[self.above.len() - count..].iter().rev();
        for Above { handle, path, .. } in nearest_first {
            // It may have had the right to write earlier, so that one does not
            // matter. Without the right to list nothing can be synced, and a
            // home directory like that must not stop a session.
            let opened = match open_at(handle, OsStr::new("."), READ_DIRECTORY) {
                Ok(opened) => opened,
                Err(Errno::ACCESS) => continue,
                Err(error) => return Err(name_path(path, error.into())),
            };
            let directory = Directory::new(opened, path.clone(), &self.directory.gate)?;
            if directory.identity.device != self.directory.identity.device {
                // The system did not tell this earlier.
                break;
            }
            directory
                .sync()
                .or_else(|error| match Errno::from_io_error(&error) {
                    // The probe refuses such a file system, so no recorder has
                    // created anything there.
                    Some(Errno::INVAL | Errno::OPNOTSUPP) => Ok(()),
                    _ => Err(name_path(path, error)),
                })?;
        }
        self.directory
            .sync()
            .map_err(|error| name_path(self.directory.path(), error))
    }
}

/// How many of the directories right above one on the device `own` are on that
/// device as well. `above` has the devices from the root on.
///
/// A new directory is on the device of the one that it is created in. Where the
/// device changes, something was mounted, and the disk on the other side is
/// none of the recorder's business: it must not stop a session.
///
/// The number can also change inside a file system, for example at a btrfs
/// subvolume. The directories above it are then left out, because that never
/// refuses a good session. It only matters if an interrupted run created one of
/// them and somebody created the subvolume in there since. A bind mount keeps
/// the number, so directories above it are synced that need not be, but they
/// are on the same disk. A directory whose device the system does not tell counts
/// as one on this disk, because leaving out a sync must have a reason.
pub(crate) fn on_same_device(above: &[Option<u64>], own: u64) -> usize {
    let same = |device: &&Option<u64>| device.is_none_or(|device| device == own);
    above.iter().rev().take_while(same).count()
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
    /// closest one above it.
    ///
    /// Each component is opened in the one before it and must not be a link.
    pub fn open_nearest(path: &Path, gate: &Gate) -> io::Result<Nearest> {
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
        let mut above = Vec::new();
        for name in names.by_ref() {
            match open_at(&directory, &name, WALK) {
                Ok(next) => {
                    above.push(Above {
                        device: identity(&directory).ok().map(|found| found.device),
                        handle: directory,
                        path: reached.clone(),
                    });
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
        let handle = open_at(&directory, OsStr::new("."), READ_DIRECTORY)
            .map_err(|error| name_path(&reached, error.into()))?;
        Ok(Nearest {
            directory: Self::new(handle, reached, gate)?,
            missing,
            above,
        })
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
            // Only a look can prove that the name does not lead to it any more.
            let is_elsewhere = match (&created, self.lookup(name)) {
                (Ok(None), _) | (_, Ok(None)) => true,
                (Ok(Some(own)), Ok(Some(found))) => *own != found,
                (Err(_), _) | (_, Err(_)) => false,
            };
            let removed = match created {
                Ok(Some(created)) => self.remove_directory_entry(name, created),
                Ok(None) => Err(replaced("the new directory")),
                Err(error) => Err(error),
            };
            NotCreated {
                source,
                leftovers: Vec::from_iter(removed.err().map(|source| Leftover {
                    retained: if is_elsewhere {
                        Retained::Unknown
                    } else {
                        self.retained(name)
                    },
                    source,
                })),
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
            Some(path) => Err(Leftover {
                retained: Retained::At(path),
                source,
            }),
            None if child.is_deleted() => Ok(()),
            None => Err(Leftover {
                retained: Retained::Unknown,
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
                leftovers: self.discard_file(&[name], &[&file]),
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
        let (path, flags) = (handle_path(file), AtFlags::SYMLINK_FOLLOW);
        self.pass(Step::Link, OsStr::new(name))
            .and_then(|()| Ok(fs::linkat(CWD, path, &self.handle, name, flags)?))
            .map_err(explain_link)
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
            .map(|_| ())
    }

    /// Like [`remove_file`](Self::remove_file), but only while the name `kept`
    /// leads to the file as well.
    pub fn remove_second_name(
        &self,
        name: &str,
        kept: &str,
        file: &File,
    ) -> Result<(), NotRemoved> {
        self.remove_checked(name, |found| {
            if self.state_of(kept, file) != NameState::ThisFile {
                return Err(NotRemoved::LastName(replaced(kept)));
            }
            Ok(Identity::from(found) == identity(file)?)
        })
        .map(|_| ())
    }

    /// Like [`remove_file`](Self::remove_file) for a file that was closed.
    /// Fails if the name is gone, because somebody else must have removed it.
    ///
    /// A network file system keeps a file whose name is removed while it is
    /// open under a hidden name, and with it the directory.
    pub fn remove_closed_file(&self, name: &str, expected: Fingerprint) -> io::Result<()> {
        match self.remove_checked(name, |found| Ok(Fingerprint::from(found) == expected)) {
            Ok(true) => Ok(()),
            Ok(false) => Err(replaced(name)),
            Err(error) => Err(error),
        }
    }

    /// Returns whether this removed the name. Otherwise it was gone already.
    fn remove_checked<E: From<io::Error>>(
        &self,
        name: &str,
        is_expected: impl FnOnce(Stat) -> Result<bool, E>,
    ) -> Result<bool, E> {
        if self.stat(OsStr::new(name))?.is_none() {
            return Ok(false);
        }
        self.pass(Step::RemoveFile, OsStr::new(name))?;
        // The check comes last, because nothing protects the name after it.
        match self.stat(OsStr::new(name))? {
            None => Ok(false),
            Some(found) if is_expected(found)? => {
                fs::unlinkat(&self.handle, name, AtFlags::empty()).map_err(io::Error::from)?;
                Ok(true)
            }
            Some(_) => Err(replaced(name).into()),
        }
    }

    fn retained(&self, name: &OsStr) -> Retained {
        match self.location() {
            Some(path) => Retained::At(path.join(name)),
            None => Retained::Unknown,
        }
    }

    /// Removes all `names` of a file that is not needed. Returns what may still
    /// be there, also under names that another program gave it.
    ///
    /// All `handles` lead to the file. Each knows another name of it.
    pub fn discard_file(&self, names: &[&str], handles: &[&File]) -> Vec<Leftover> {
        let Some(file) = handles.first() else {
            return Vec::new();
        };
        let mut left = Vec::new();
        for name in names {
            let Err(source) = self.remove_file(name, file) else {
                continue;
            };
            if matches!(
                self.state_of(name, file),
                NameState::ThisFile | NameState::Unknown
            ) {
                left.push(Leftover {
                    retained: self.retained(OsStr::new(name)),
                    source,
                });
            }
        }
        // A server that does not know the file any more has removed it.
        let links = link_count(file).unwrap_or(0);
        if links <= left.len() as u64 {
            return left;
        }
        let mut found = left.len() as u64;
        let others = self.names().unwrap_or_default();
        for name in others {
            if names.iter().any(|own| name == **own)
                || self.state_of_entry(&name, file) != NameState::ThisFile
            {
                continue;
            }
            found += 1;
            if !is_hidden(&name) {
                left.push(Leftover {
                    retained: self.retained(&name),
                    source: replaced("the file"),
                });
            }
        }
        if links > found {
            let directory = self.location();
            let outside = handles
                .iter()
                .filter_map(|handle| location(handle))
                .find(|path| path.parent() != directory.as_deref());
            left.push(Leftover {
                retained: outside.map_or(Retained::Unknown, Retained::At),
                source: replaced("the file"),
            });
        }
        left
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
        Ok(check_access(&self.handle)?)
    }

    /// Whether the name is taken, also by a link that leads nowhere. Fails if
    /// the file system cannot store the name.
    pub fn is_taken(&self, name: &str) -> io::Result<bool> {
        self.pass(Step::TryName, OsStr::new(name))?;
        Ok(self.lookup(OsStr::new(name))?.is_some())
    }

    pub fn state_of(&self, name: &str, file: &File) -> NameState {
        self.state_of_entry(OsStr::new(name), file)
    }

    fn state_of_entry(&self, name: &OsStr, file: &File) -> NameState {
        if self.pass(Step::Examine, name).is_err() {
            return NameState::Unknown;
        }
        match (self.lookup(name), identity(file)) {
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
        Self::read_names(Dir::read_from(&self.handle)?)
    }

    /// Start a fresh listing at the held directory even if its path has changed.
    pub fn reservation_names(&self) -> io::Result<Vec<OsString>> {
        #[cfg(target_os = "linux")]
        {
            reservation_scan(|flags| open_at(&self.handle, OsStr::new("."), flags))
        }
        #[cfg(not(target_os = "linux"))]
        self.names()
    }

    fn read_names(entries: Dir) -> io::Result<Vec<OsString>> {
        let mut names = Vec::new();
        for entry in entries {
            let name = entry?.file_name().to_bytes().to_owned();
            if name != b"." && name != b".." {
                names.push(OsStr::from_bytes(&name).to_owned());
            }
        }
        Ok(names)
    }

    /// Whether the path still leads here without any link.
    pub fn is_at_its_path(&self) -> bool {
        Self::open_nearest(&self.path, &self.gate).is_ok_and(|found| {
            found.missing.is_empty() && found.directory.identity == self.identity
        })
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

/// Updating the directory access time can wait for disk writes while a
/// Recording Trigger is pending. If the owner or file system disallows
/// NOATIME, open normally. Never retry a failed or partial listing.
#[cfg(target_os = "linux")]
pub(crate) fn reservation_scan(
    mut open: impl FnMut(OFlags) -> Result<OwnedFd, Errno>,
) -> io::Result<Vec<OsString>> {
    let fd = match open(READ_DIRECTORY | OFlags::NOATIME) {
        Err(Errno::PERM | Errno::ACCESS | Errno::INVAL | Errno::OPNOTSUPP | Errno::NOSYS) => {
            open(READ_DIRECTORY)?
        }
        result => result?,
    };
    Directory::read_names(Dir::new(fd)?)
}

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
    let is_known = match leads_to(&path, handle) {
        Ok(leads_here) => leads_here,
        Err(error) => error == Errno::ACCESS && !text.as_bytes().ends_with(DELETED),
    };
    is_known.then_some(path)
}

/// Whether the path leads to the open file or directory. Fails if this process
/// cannot follow it.
pub(crate) fn leads_to(path: &Path, handle: &File) -> Result<bool, Errno> {
    match fs::lstat(path) {
        Ok(found) => Ok(Identity::from(found) == fs::fstat(handle)?.into()),
        Err(Errno::NOENT | Errno::NOTDIR) => Ok(false),
        Err(error) => Err(error),
    }
}

/// How many names the file has.
pub(crate) fn link_count(file: &File) -> io::Result<u64> {
    Ok(fs::fstat(file)?.st_nlink)
}

pub(crate) fn replaced(what: &str) -> io::Error {
    io::Error::other(format!("{what} was moved or replaced by another program"))
}

/// Whether this process may create and remove files in the directory.
fn check_access(directory: impl AsFd) -> Result<(), Errno> {
    let access = Access::WRITE_OK | Access::EXEC_OK;
    fs::accessat(directory, ".", access, AtFlags::EACCESS)
}

/// Whether a file system gave this name to a file that was removed while it was
/// open. The file goes away once it is closed.
///
/// NFS, FUSE and SMB on Linux continue the name with so many of these
/// hexadecimal digits. SMB has the first form in Linux 6.17 to 7.0 and the second
/// one since. Any other name is one that somebody chose.
fn is_hidden(name: &OsStr) -> bool {
    const LOWER: &[u8] = b"0123456789abcdef";
    const UPPER: &[u8] = b"0123456789ABCDEF";
    [
        (".nfs", 24..=24, LOWER),
        (".fuse_hidden", 16..=16, LOWER),
        (".__smb", 4..=4, UPPER),
        (".__smbfile_silly", 1..=8, LOWER),
    ]
    .iter()
    .any(|(prefix, length, digits)| {
        let number = name.as_bytes().strip_prefix(prefix.as_bytes());
        number.is_some_and(|number| {
            length.contains(&number.len())
                && number.iter().all(|digit| digits.contains(digit))
                && (length.start() == length.end() || number == b"0" || number[0] != b'0')
        })
    })
}

fn name_path(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

fn open_at(directory: impl AsFd, name: &OsStr, flags: OFlags) -> Result<OwnedFd, Errno> {
    retry_on_intr(|| fs::openat(&directory, name, flags, Mode::empty()))
}

/// Names the component of a path that could not be opened as a directory.
fn explain(directory: impl AsFd, name: &OsStr, path: &Path, error: Errno) -> io::Error {
    if matches!(error, Errno::NOTDIR | Errno::LOOP) {
        let is_link = fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|found| FileType::from_raw_mode(found.st_mode) == FileType::Symlink);
        let problem = if is_link {
            "is a symbolic link that was not there before"
        } else {
            "is not a directory"
        };
        return io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("{} {problem}", path.display()),
        );
    }
    name_path(path, error.into())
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
