//! The installed version that this program belongs to.

use std::{
    env,
    fs::{self, TryLockError},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
    thread,
    time::Duration,
};

use crate::{
    Error,
    commands::invocation,
    disk::HeldLock,
    installation::LOCK,
    manifest::{CAMERA_PROGRAM, CameraProgram, Manifest},
    ownership::{is_empty_file, is_file_with, open_directory},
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
        let Some(root) = installation_root(directory) else {
            return Ok(None);
        };
        check_lock(root, directory)?;
        Ok(Some(Self {
            manifest: read_manifest(directory)?,
            directory: directory.to_owned(),
        }))
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// How to invoke the recorder of this version in a shell.
    pub fn recorder_command(&self) -> String {
        invocation("cam-recorder", &self.directory.join("cam-recorder"))
    }

    /// The camera program and what it was built against, or `None` if this
    /// version was installed without one. Refuses a file that is not the one that
    /// was installed with this recorder.
    pub fn camera_program(&self) -> Result<Option<(PathBuf, &CameraProgram)>, Error> {
        let Some(built) = &self.manifest.camera_program else {
            return Ok(None);
        };
        let path = self.directory.join(CAMERA_PROGRAM);
        let record = self.manifest.files.get(CAMERA_PROGRAM);
        if record.is_some_and(|record| is_file_with(&path, record)) {
            Ok(Some((path, built)))
        } else {
            Err(Error::Program {
                path,
                problem: "it is not the one that was installed with this recorder".to_owned(),
            })
        }
    }
}

pub(crate) fn check_lock(root: &Path, directory: &Path) -> Result<(), Error> {
    let lock = root.join(LOCK);
    if !is_empty_file(&lock) {
        return Err(Error::Damaged {
            version: directory.display().to_string(),
            problem: format!(
                "{} is missing or invalid. Run the installer again",
                lock.display()
            ),
        });
    }
    Ok(())
}

pub(crate) fn this_program() -> Result<PathBuf, Error> {
    env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|error| Error::disk("find", "the running program", error))
}

/// The layout identifies an installed program even if its files are damaged.
pub(crate) fn installation_root(directory: &Path) -> Option<&Path> {
    let name = directory.file_name()?.to_str()?;
    let versions = directory.parent()?;
    if versions.file_name()? == VERSIONS && is_version_name(name, is_count) {
        versions.parent()
    } else {
        None
    }
}

/// The version that this program holds.
enum Held {
    Nothing,
    /// A thread tries to lock this directory.
    Waiting(PathBuf),
    Version {
        directory: PathBuf,
        _lock: HeldLock,
    },
}

static HELD: Mutex<Held> = Mutex::new(Held::Nothing);

fn held() -> MutexGuard<'static, Held> {
    HELD.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keeps the installed version of this program from being deleted by an update
/// until the program ends. A program calls this when it starts.
///
/// An update also looks for running programs, but Linux hides from it what a
/// program with special rights runs.
///
/// Does nothing for a program that was not installed. It never fails and never
/// waits, because a recorder that works is worth more than files that are certain
/// to stay. If an installer is just looking at the version, a thread goes on
/// trying.
pub fn keep_version_in_use() {
    let Some(directory) = this_program()
        .ok()
        .and_then(|program| program.parent().map(Path::to_owned))
        .filter(|directory| installation_root(directory).is_some())
    else {
        return;
    };
    if !matches!(*held(), Held::Nothing) {
        return;
    }
    *held() = Held::Waiting(directory.clone());
    if !is_settled(&directory) {
        // Without the thread, /proc still shows most programs.
        let _ = thread::Builder::new().spawn(move || {
            let mut pause = Duration::from_millis(10);
            while !is_settled(&directory) {
                thread::sleep(pause);
                pause = (pause * 2).min(LONGEST_PAUSE);
            }
        });
    }
}

const LONGEST_PAUSE: Duration = Duration::from_millis(500);

/// Tries to lock the version for this program. Returns whether there is nothing
/// more to do.
fn is_settled(directory: &Path) -> bool {
    let mut held = held();
    if !matches!(*held, Held::Waiting(_)) {
        return true;
    }
    *held = match lock_version(directory) {
        Ok(lock) => Held::Version {
            directory: directory.to_owned(),
            _lock: lock,
        },
        Err(TryLockError::WouldBlock) => return false,
        // The version is gone, or the file system has no locks.
        Err(TryLockError::Error(_)) => Held::Nothing,
    };
    true
}

/// Locks the directory of a version, together with other programs. The directory
/// itself has the lock, because a file in it can be replaced.
pub(crate) fn lock_version(directory: &Path) -> Result<HeldLock, TryLockError> {
    let lock = HeldLock(open_directory(directory).map_err(TryLockError::Error)?);
    lock.0.try_lock_shared()?;
    Ok(lock)
}

/// Whether this program itself holds the version in a directory, or soon will.
pub(crate) fn is_held_here(directory: &Path) -> bool {
    match &*held() {
        Held::Waiting(own) | Held::Version { directory: own, .. } => {
            directory.canonicalize().is_ok_and(|found| found == *own)
        }
        Held::Nothing => false,
    }
}

/// Lets this program delete its own version. It does not need its files any
/// more once it changes the installation.
pub(crate) fn release_version() {
    *held() = Held::Nothing;
}
