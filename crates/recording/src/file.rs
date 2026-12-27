//! Opening the file that was checked, and nothing else.

use crate::file_state::{Change, FileState};
use std::{
    fs::{File, Metadata},
    io,
    path::Path,
    sync::OnceLock,
};

/// A regular file that stays the same file until it is closed, whatever happens
/// to its name.
pub(crate) struct PinnedFile {
    file: File,
    state: FileState,
    /// The first change that was noticed. What was read before can be a mixture,
    /// also if the file looks the same again later.
    change: OnceLock<&'static str>,
}

impl PinnedFile {
    /// Fails if the last part of the path is a link. Somebody made it after the
    /// links were followed, and it can lead to a file with another name.
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        // The first look keeps devices and pipes from being opened at all.
        require_regular(&std::fs::metadata(path)?)?;
        Self::open_checked(path)
    }

    /// The second look is about the file that was really opened.
    fn open_checked(path: &Path) -> io::Result<Self> {
        Self::of(system::open(path)?)
    }

    /// The same file as it is now, whatever happened to it since it was opened.
    pub(crate) fn again(&self) -> io::Result<Self> {
        Self::of(self.file.try_clone()?)
    }

    fn of(file: File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        require_regular(&metadata)?;
        let state = FileState::of(&metadata);
        Ok(Self {
            file,
            state,
            change: OnceLock::new(),
        })
    }

    /// The size when the file was opened.
    pub(crate) fn bytes(&self) -> u64 {
        self.state.bytes()
    }

    pub(crate) fn state(&self) -> FileState {
        self.state
    }

    pub(crate) fn state_now(&self) -> io::Result<FileState> {
        Ok(FileState::of(&self.file.metadata()?))
    }

    /// Fails from the first noticed change on, and says what to do.
    pub(crate) fn require_unchanged(&self) -> Result<(), &'static str> {
        if let Some(problem) = self.change.get() {
            return Err(problem);
        }
        let change = match self.file.metadata() {
            Ok(metadata) => self.state.change(&metadata),
            Err(_) => Some(Change::Content),
        };
        let problem = match change {
            None => return Ok(()),
            Some(Change::Content) => "the recording changed after it was opened, open it again",
            Some(Change::PerhapsOnlyName) => {
                "the recording, its name or its permissions changed after it was opened, \
                 open it again"
            }
        };
        Err(self.change.get_or_init(|| problem))
    }

    /// Reads a part of the file. The caller has checked that the length is
    /// reasonable, here it only must lie inside the file.
    pub(crate) fn read_into(
        &self,
        offset: u64,
        length: u64,
        bytes: &mut Vec<u8>,
    ) -> io::Result<()> {
        let is_inside = offset
            .checked_add(length)
            .is_some_and(|end| end <= self.bytes());
        let length = usize::try_from(length).ok().filter(|_| is_inside);
        let length = length.ok_or(io::ErrorKind::UnexpectedEof)?;
        if bytes.capacity() < length {
            bytes.try_reserve_exact(length - bytes.len())?;
        }
        bytes.resize(length, 0);
        system::read_exact_at(&self.file, bytes, offset)
    }
}

/// Opens a regular file for reading and nothing else. A link in its place is not
/// followed, and a pipe or a device is refused without waiting for it.
pub fn open_regular(path: &Path) -> io::Result<File> {
    PinnedFile::open(path).map(|pinned| pinned.file)
}

fn replaced_by_link() -> io::Error {
    let problem = "the recording was replaced by a link while it was opened, open it again";
    io::Error::new(io::ErrorKind::InvalidInput, problem)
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
    use super::{File, Path, io, replaced_by_link};
    use rustix::{
        fs::{Mode, OFlags},
        io::Errno,
    };
    use std::os::unix::fs::FileExt;

    /// A pipe that took the name after the first look does not block the open.
    pub(super) fn open(path: &Path) -> io::Result<File> {
        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
        match rustix::fs::open(path, flags | OFlags::NOFOLLOW, Mode::empty()) {
            Ok(file) => Ok(file.into()),
            Err(Errno::LOOP) => Err(replaced_by_link()),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn read_exact_at(file: &File, bytes: &mut [u8], offset: u64) -> io::Result<()> {
        file.read_exact_at(bytes, offset)
    }
}

#[cfg(windows)]
mod system {
    use super::{File, Path, io, replaced_by_link};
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
        let file = File::open(path)?;
        if std::fs::symlink_metadata(path)?.is_symlink() {
            return Err(replaced_by_link());
        }
        Ok(file)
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
            assert_eq!(file.require_unchanged(), Ok(()));
        }
        assert_eq!(file.bytes(), 7);
        let mut bytes = Vec::new();
        file.read_into(1, 3, &mut bytes).unwrap();
        assert_eq!(bytes, b"hec");
    }

    #[test]
    fn nothing_outside_the_file_is_read_or_allocated() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a.h5");
        std::fs::write(&path, "checked").unwrap();
        let file = PinnedFile::open(&path).unwrap();
        let mut bytes = vec![42];
        file.read_into(7, 0, &mut bytes).unwrap();
        assert!(bytes.is_empty());
        for (offset, length) in [(0, 8), (8, 0), (1, u64::MAX), (u64::MAX, 1)] {
            assert!(
                file.read_into(offset, length, &mut bytes).is_err(),
                "{offset} {length}"
            );
        }
    }

    #[test]
    fn a_change_shows_in_the_size_or_the_time_and_stays_known() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a.h5");
        std::fs::write(&path, "checked").unwrap();
        let set_time = |seconds| {
            let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
            let writer = File::options().write(true).open(&path).unwrap();
            writer.set_modified(time).unwrap();
        };
        set_time(1_000_000_000);
        let problem = Err("the recording changed after it was opened, open it again");
        let file = PinnedFile::open(&path).unwrap();
        assert_eq!(file.require_unchanged(), Ok(()));
        set_time(1_000_000_001);
        assert_eq!(file.require_unchanged(), problem, "another time");
        set_time(1_000_000_000);
        assert_eq!(file.require_unchanged(), problem, "it has changed before");
        // The last look at a deleted file says nothing about other changes.
        #[cfg(unix)]
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            file.require_unchanged(),
            problem,
            "it was changed and deleted"
        );
        std::fs::write(&path, "checked").unwrap();
        set_time(1_000_000_000);

        let file = PinnedFile::open(&path).unwrap();
        std::fs::write(&path, "checked again").unwrap();
        set_time(1_000_000_000);
        assert_eq!(file.require_unchanged(), problem, "another size");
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
                let opened = PinnedFile::open_checked(path);
                send.send(opened.err().map(|error| error.kind())).unwrap();
            }
        });
        for _ in 0..2 {
            let refused = receive.recv_timeout(std::time::Duration::from_secs(20));
            assert_eq!(refused.unwrap(), Some(io::ErrorKind::InvalidInput));
        }
    }
}
