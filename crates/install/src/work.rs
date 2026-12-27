//! Directories for what is loaded and built.
//!
//! They are in the directory of the installation, where nobody else can write, and
//! only one process at a time changes that. A directory is removed at the end. What a
//! killed installer left is removed by the next one.

use std::path::{Path, PathBuf};

use crate::{
    Error,
    disk::{Disk, PLAIN},
    ownership::{exists, is_directory, is_incomplete, read_text},
};

/// Their names. Building needs what was loaded.
pub(crate) const LOADED: &str = "loaded";
pub(crate) const BUILT: &str = "built";
const NAMES: [&str; 2] = [LOADED, BUILT];

/// Proves whose directory it is, and keeps programs for backups from copying it. The
/// first line is that of the standard for such files.
const MARK: &str = "CACHEDIR.TAG";
const MARK_TEXT: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
    # The installer of cam-recorder removes this directory.\n";

pub(crate) struct Work<'a> {
    pub path: PathBuf,
    disk: &'a Disk,
}

impl<'a> Work<'a> {
    /// Creates a directory in `root`, which only this user can read.
    pub fn create(disk: &'a Disk, root: &Path, name: &str) -> Result<Self, Error> {
        let path = root.join(name);
        disk.create_private_directory(&path)?;
        let work = Self { path, disk };
        disk.write_text(&work.path.join(MARK), MARK_TEXT.as_bytes(), PLAIN)?;
        Ok(work)
    }
}

impl Drop for Work<'_> {
    fn drop(&mut self) {
        // The next change tries it again.
        let _ = remove(self.disk, &self.path);
    }
}

/// Refuses something of somebody else in these places.
pub(crate) fn check(root: &Path) -> Result<(), Error> {
    let mut paths = NAMES.iter().map(|name| root.join(name));
    match paths.find(|path| exists(path) && !is_own(path)) {
        Some(path) => Err(Error::Unexpected(path)),
        None => Ok(()),
    }
}

/// Removes what a killed installer left.
pub(crate) fn remove_all(disk: &Disk, root: &Path) -> Result<(), Error> {
    NAMES
        .iter()
        .try_for_each(|name| remove(disk, &root.join(name)))
}

fn remove(disk: &Disk, path: &Path) -> Result<(), Error> {
    if !exists(path) {
        return Ok(());
    }
    disk.remove_tree(path, MARK, is_own)
}

fn is_own(path: &Path) -> bool {
    let mark = path.join(MARK);
    is_directory(path)
        && (read_text(&mark).is_ok_and(|text| text == MARK_TEXT.as_bytes())
            // It was killed before it could write that.
            || path.read_dir().is_ok_and(|mut entries| entries.all(|entry| {
                entry.is_ok_and(|entry| entry.file_name() == MARK && is_incomplete(&mark))
            })))
}
