//! How the installer recognises what is its own.
//!
//! It only removes or replaces what one of these functions recognises by its
//! name, its kind and its content, or the target of a link, right before that. A
//! name alone proves nothing. Everything else stays and is named.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
};

use crate::manifest::FileRecord;

/// The permissions of a file that this installer has not finished writing. No
/// other program leaves a file that can be written, but not even be read.
pub(crate) const INCOMPLETE: u32 = 0o200;

/// The longest manifest or settings that are read, and so also written.
pub(crate) const LONGEST_TEXT: u64 = 1 << 20;

pub(crate) fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// Whether this is a directory itself, and not a link to one.
pub(crate) fn is_directory(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|found| found.is_dir())
}

pub(crate) fn is_link_to(path: &Path, is_target: impl FnOnce(&Path) -> bool) -> bool {
    fs::read_link(path).is_ok_and(|target| is_target(&target))
}

pub(crate) fn is_file_with(path: &Path, record: &FileRecord) -> bool {
    record_of(path).is_ok_and(|found| found == *record)
}

pub(crate) fn is_empty_file(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|found| is_empty(&found))
}

pub(crate) fn is_empty(found: &fs::Metadata) -> bool {
    found.is_file() && found.len() == 0
}

pub(crate) fn is_incomplete(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|found| found.is_file() && found.permissions().mode() & 0o7777 == INCOMPLETE)
}

/// Describes a file that must be one itself.
pub(crate) fn record_of(path: &Path) -> io::Result<FileRecord> {
    FileRecord::read(open_file(path)?)
}

/// Reads a manifest or settings.
pub(crate) fn read_text(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open_file(path)?
        .take(LONGEST_TEXT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LONGEST_TEXT {
        return Err(io::Error::other("it is too long"));
    }
    Ok(bytes)
}

/// Opens a file, but no link, device or named pipe, which could wait forever.
pub(crate) fn open_file(path: &Path) -> io::Result<File> {
    let check = |found: fs::Metadata| {
        if found.is_file() {
            Ok(())
        } else {
            Err(io::Error::other("it is not a regular file"))
        }
    };
    check(path.symlink_metadata()?)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    // It can have been replaced since.
    check(file.metadata()?)?;
    Ok(file)
}

/// Opens a directory, but no link to one, so that it can be locked.
pub(crate) fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)
}
