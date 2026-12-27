//! The installed version that this program belongs to.

use std::{
    env,
    fs::{self, File, TryLockError},
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    thread,
    time::Duration,
};

use crate::{
    Error,
    disk::HeldLock,
    installation::LOCK,
    manifest::{CAMERA_PROGRAM, CameraProgram, FileRecord, MANIFEST, Manifest},
    versions::{VERSIONS, is_count, is_version_name, read_manifest},
};

/// The installed version that the running program belongs to.
///
/// An update does not change it. The recorder must start its camera program from
/// here and not through `PATH`, so that both always have the same version.
#[derive(Clone, Debug)]
pub struct InstalledVersion {
    directory: PathBuf,
    manifest: Manifest,
}

impl InstalledVersion {
    /// `None` if the program was not installed, for example after `cargo build`
    /// or in the directory of a release that was only unpacked.
    pub fn of_this_program() -> Result<Option<Self>, Error> {
        let program = this_program()?;
        program.parent().map_or(Ok(None), Self::in_directory)
    }

    pub(crate) fn in_directory(directory: &Path) -> Result<Option<Self>, Error> {
        if !is_installed(directory) {
            return Ok(None);
        }
        Ok(Some(Self {
            manifest: read_manifest(directory)?,
            directory: directory.to_owned(),
        }))
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// The camera program and what it was built against, or `None` if this
    /// version was installed without one. Refuses a file that is not the one that
    /// was installed with this recorder.
    pub fn camera_program(&self) -> Result<Option<(PathBuf, &CameraProgram)>, Error> {
        let Some(built) = &self.manifest.camera_program else {
            return Ok(None);
        };
        let path = self.directory.join(CAMERA_PROGRAM);
        let found = FileRecord::of(&path).map_err(|error| Error::disk("read", &path, error))?;
        if self.manifest.files.get(CAMERA_PROGRAM) == Some(&found) {
            Ok(Some((path, built)))
        } else {
            Err(Error::Program {
                path,
                problem: "it is not the one that was installed with this recorder".to_owned(),
            })
        }
    }
}

fn this_program() -> Result<PathBuf, Error> {
    env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|error| Error::disk("find", "the running program", error))
}

/// Whether this is the directory of a version in an installation.
fn is_installed(directory: &Path) -> bool {
    let name = directory.file_name().and_then(|name| name.to_str());
    let versions = directory.parent();
    name.is_some_and(|name| is_version_name(name, is_count))
        && versions
            .and_then(Path::file_name)
            .is_some_and(|name| name == VERSIONS)
        && versions
            .and_then(Path::parent)
            .is_some_and(|root| root.join(LOCK).is_file())
}

static HELD: Mutex<Option<HeldLock>> = Mutex::new(None);

/// Keeps the installed version of this program from being deleted by an update
/// until the program ends. A program calls this when it starts. So far only the
/// installer does.
///
/// An update also looks for running programs, but Linux hides from it what a
/// program with special rights runs.
///
/// Does nothing for a program that was not installed. It never fails, because a
/// recorder that works is worth more than files that are certain to stay.
pub fn keep_version_in_use() {
    if let Ok(program) = this_program()
        && let Some(directory) = program.parent()
        && let Some(lock) = lock_version(directory)
    {
        *HELD.lock().unwrap_or_else(PoisonError::into_inner) = Some(lock);
    }
}

pub(crate) fn lock_version(directory: &Path) -> Option<HeldLock> {
    if !is_installed(directory) {
        return None;
    }
    let lock = HeldLock(File::open(directory.join(MANIFEST)).ok()?);
    for _ in 0..20 {
        match lock.0.try_lock_shared() {
            Ok(()) => return Some(lock),
            // An installer looks whether the version is in use, which is short.
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(10)),
            Err(TryLockError::Error(_)) => return None,
        }
    }
    None
}

/// Lets this program delete its own version. It does not need its files any
/// more once it changes the installation.
pub(crate) fn release_version() {
    *HELD.lock().unwrap_or_else(PoisonError::into_inner) = None;
}
