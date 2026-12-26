//! Opening the file that was checked, and nothing else.

use std::{
    fs::{File, Metadata},
    io,
    path::Path,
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
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        Self::of(open_regular(path)?)
    }

    pub(crate) fn of(file: File) -> io::Result<Self> {
        require_regular(&file.metadata()?)?;
        let state = FileState::of(&file.metadata()?);
        Ok(Self { file, state })
    }

    /// The size when the file was opened.
    pub(crate) fn bytes(&self) -> u64 {
        self.state.bytes
    }

    pub(crate) fn is_unchanged(&self) -> bool {
        self.file
            .metadata()
            .is_ok_and(|metadata| FileState::of(&metadata) == self.state)
    }

    /// Reads a part of the file. The caller has checked that the length is
    /// reasonable, here it only must lie inside the file.
    pub(crate) fn read(&self, offset: u64, length: u64) -> io::Result<Vec<u8>> {
        let is_inside = offset
            .checked_add(length)
            .is_some_and(|end| end <= self.bytes());
        let mut bytes = Vec::new();
        let length = usize::try_from(length).ok().filter(|_| is_inside);
        let length = length.ok_or(io::ErrorKind::UnexpectedEof)?;
        bytes.try_reserve_exact(length)?;
        bytes.resize(length, 0);
        system::read_exact_at(&self.file, &mut bytes, offset)?;
        Ok(bytes)
    }
}

/// Opens a regular file for reading and nothing else. A pipe or a device is
/// refused without waiting for it.
pub fn open_regular(path: &Path) -> io::Result<File> {
    // The first look keeps devices and pipes from being opened at all.
    require_regular(&std::fs::metadata(path)?)?;
    open_checked(path)
}

/// Like [`open_regular`], but the last part of the path must not be a symbolic
/// link. On systems other than Unix there is a moment in which one can take the
/// place of the file.
pub fn open_regular_no_link(path: &Path) -> io::Result<File> {
    require_regular(&std::fs::symlink_metadata(path)?)?;
    let file = system::open_no_link(path)?;
    require_regular(&file.metadata()?)?;
    Ok(file)
}

/// The second look is about the file that was really opened.
fn open_checked(path: &Path) -> io::Result<File> {
    let file = system::open(path)?;
    require_regular(&file.metadata()?)?;
    Ok(file)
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

#[cfg(unix)]
mod system {
    use super::{File, Path, io};
    use rustix::fs::{Mode, OFlags};
    use std::os::unix::fs::FileExt;

    /// A pipe that took the name after the first look does not block the open.
    pub(super) fn open(path: &Path) -> io::Result<File> {
        open_with(path, OFlags::empty())
    }

    pub(super) fn open_no_link(path: &Path) -> io::Result<File> {
        open_with(path, OFlags::NOFOLLOW)
    }

    fn open_with(path: &Path, more: OFlags) -> io::Result<File> {
        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
        Ok(rustix::fs::open(path, flags | more, Mode::empty())?.into())
    }

    pub(super) fn read_exact_at(file: &File, bytes: &mut [u8], offset: u64) -> io::Result<()> {
        file.read_exact_at(bytes, offset)
    }
}

#[cfg(windows)]
mod system {
    use super::{File, Path, io};
    use std::{
        os::windows::fs::FileExt,
        path::{Component, Prefix},
    };

    pub(super) fn open(path: &Path) -> io::Result<File> {
        if !is_on_disk(&path.canonicalize()?) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a recording must be a regular file",
            ));
        }
        File::open(path)
    }

    pub(super) fn open_no_link(path: &Path) -> io::Result<File> {
        open(path)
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

    /// This moves the position of the handle, but nothing here uses it.
    pub(super) fn read_exact_at(file: &File, bytes: &mut [u8], offset: u64) -> io::Result<()> {
        let mut done = 0;
        while done < bytes.len() {
            match file.seek_read(&mut bytes[done..], offset + done as u64) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(count) => done += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_stays_the_one_that_was_opened_when_another_takes_its_name() {
        let directory = tempfile::tempdir().unwrap();
        let (path, other) = (directory.path().join("a.h5"), directory.path().join("b"));
        std::fs::write(&path, "checked").unwrap();
        std::fs::write(&other, "exchanged").unwrap();
        let file = PinnedFile::open(&path).unwrap();
        // Windows does not let a name be taken from an open file.
        if std::fs::rename(&other, &path).is_ok() {
            assert!(file.is_unchanged());
        }
        assert_eq!(file.bytes(), 7);
        assert_eq!(file.read(1, 3).unwrap(), b"hec");
    }

    #[test]
    fn nothing_outside_the_file_is_read_or_allocated() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a.h5");
        std::fs::write(&path, "checked").unwrap();
        let file = PinnedFile::open(&path).unwrap();
        assert_eq!(file.read(7, 0).unwrap(), b"");
        for (offset, length) in [(0, 8), (8, 0), (1, u64::MAX), (u64::MAX, 1)] {
            assert!(file.read(offset, length).is_err(), "{offset} {length}");
        }
    }

    #[test]
    fn a_change_shows_in_the_size_or_the_time() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a.h5");
        std::fs::write(&path, "checked").unwrap();
        let set_time = |seconds| {
            let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
            let writer = File::options().write(true).open(&path).unwrap();
            writer.set_modified(time).unwrap();
        };
        set_time(1_000_000_000);
        let file = PinnedFile::open(&path).unwrap();
        assert!(file.is_unchanged());
        set_time(1_000_000_001);
        assert!(!file.is_unchanged(), "same size, another time");
        std::fs::write(&path, "checked again").unwrap();
        set_time(1_000_000_000);
        assert!(!file.is_unchanged(), "same time, another size");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_only_followed_on_request() {
        let directory = tempfile::tempdir().unwrap();
        let (path, link) = (directory.path().join("a.h5"), directory.path().join("link"));
        std::fs::write(&path, "checked").unwrap();
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(open_regular(&link).is_ok());
        assert!(open_regular_no_link(&path).is_ok());
        assert!(open_regular_no_link(&link).is_err());
        // As if it had taken the name after the first look.
        assert!(system::open_no_link(&link).is_err());
    }

    /// As if a pipe had taken the name after the first look.
    #[cfg(unix)]
    #[test]
    fn a_pipe_or_device_that_slips_in_is_refused_without_waiting() {
        let directory = tempfile::tempdir().unwrap();
        let pipe = directory.path().join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for path in [&pipe, Path::new("/dev/zero")] {
                let opened = open_checked(path);
                send.send(opened.err().map(|error| error.kind())).unwrap();
            }
        });
        for _ in 0..2 {
            let refused = receive.recv_timeout(std::time::Duration::from_secs(20));
            assert_eq!(refused.unwrap(), Some(io::ErrorKind::InvalidInput));
        }
    }
}
