//! Opening the file that was checked, and nothing else.

use std::{
    fs::{File, Metadata},
    io,
    path::{Path, PathBuf},
    time::SystemTime,
};

/// A regular file that stays the same file until it is closed, whatever happens
/// to its name.
pub(crate) struct PinnedFile {
    file: File,
    state: FileState,
}

/// What changes when somebody writes to an open file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileState {
    bytes: u64,
    modified: Option<SystemTime>,
}

impl FileState {
    fn of(metadata: &Metadata) -> Self {
        Self {
            bytes: metadata.len(),
            modified: metadata.modified().ok(),
        }
    }
}

impl PinnedFile {
    /// Opens a file and hands `open` a path that leads to this very file, even
    /// if another one has taken its name in the meantime.
    pub(crate) fn open<T>(path: &Path, open: impl FnOnce(&Path) -> T) -> io::Result<(Self, T)> {
        // The first look keeps devices and pipes from being opened at all. The
        // second one is about the file that was really opened.
        require_regular(&std::fs::metadata(path)?)?;
        let file = system::open(path)?;
        let metadata = file.metadata()?;
        require_regular(&metadata)?;
        let opened = open(&system::path_to(&file, path));
        let file = system::keep(file, path)?;
        let state = FileState::of(&metadata);
        Ok((Self { file, state }, opened))
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.state.bytes
    }

    pub(crate) fn metadata(&self) -> io::Result<Metadata> {
        self.file.metadata()
    }

    pub(crate) fn is_unchanged(&self) -> bool {
        self.metadata()
            .is_ok_and(|metadata| FileState::of(&metadata) == self.state)
    }
}

fn require_regular(metadata: &Metadata) -> io::Result<()> {
    let problem = if metadata.is_file() {
        return Ok(());
    } else if metadata.is_dir() {
        "a recording must be a regular file, this is a directory"
    } else {
        "a recording must be a regular file"
    };
    Err(io::Error::new(io::ErrorKind::InvalidInput, problem))
}

/// Unix can open a file again through its descriptor.
#[cfg(unix)]
mod system {
    use super::{File, Path, PathBuf, io};
    use rustix::fs::{Mode, OFlags};
    use std::os::fd::AsRawFd;

    /// A pipe that took the name after the first look does not block the open.
    pub(super) fn open(path: &Path) -> io::Result<File> {
        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
        Ok(rustix::fs::open(path, flags, Mode::empty())?.into())
    }

    pub(super) fn path_to(file: &File, _: &Path) -> PathBuf {
        let directory = if cfg!(target_os = "linux") {
            "/proc/self/fd"
        } else {
            "/dev/fd"
        };
        format!("{directory}/{}", file.as_raw_fd()).into()
    }

    pub(super) fn keep(file: File, _: &Path) -> io::Result<File> {
        Ok(file)
    }
}

/// Windows cannot open a file by its handle, but a handle can keep the file from
/// being renamed or deleted.
#[cfg(windows)]
mod system {
    use super::{File, Path, PathBuf, io};
    use std::{
        fs::OpenOptions,
        os::windows::fs::OpenOptionsExt,
        path::{Component, Prefix},
    };

    const FILE_SHARE_READ: u32 = 1;
    const FILE_SHARE_WRITE: u32 = 2;

    pub(super) fn open(path: &Path) -> io::Result<File> {
        if !is_on_disk(&path.canonicalize()?) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a recording must be a regular file",
            ));
        }
        OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(path)
    }

    /// Names such as `NUL` and `\\.\pipe\x` lead to devices.
    fn is_on_disk(canonical: &Path) -> bool {
        let Some(Component::Prefix(prefix)) = canonical.components().next() else {
            return false;
        };
        match prefix.kind() {
            Prefix::VerbatimDisk(_) | Prefix::Disk(_) => true,
            Prefix::VerbatimUNC(_, share) | Prefix::UNC(_, share) => {
                !share.eq_ignore_ascii_case("pipe")
            }
            Prefix::Verbatim(_) | Prefix::DeviceNS(_) => false,
        }
    }

    pub(super) fn path_to(_: &File, path: &Path) -> PathBuf {
        path.into()
    }

    /// Exchanges the guard for a handle that lets others rename and delete.
    pub(super) fn keep(guard: File, path: &Path) -> io::Result<File> {
        let file = File::open(path)?;
        drop(guard);
        Ok(file)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn another_file_cannot_slip_in_between_the_check_and_the_opening() {
        let directory = tempfile::tempdir().unwrap();
        let (path, other) = (directory.path().join("a.h5"), directory.path().join("b"));
        std::fs::write(&path, "checked").unwrap();
        std::fs::write(&other, "exchanged").unwrap();

        let (file, content) = PinnedFile::open(&path, |pinned| {
            std::fs::rename(&other, &path).unwrap();
            std::fs::read_to_string(pinned).unwrap()
        })
        .unwrap();
        assert_eq!(content, "checked");
        assert_eq!(file.bytes(), 7);
        assert!(file.is_unchanged());
    }
}
