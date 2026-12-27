//! The installed versions and the link that says which of them is active.
//!
//! ```text
//! versions/NAME/        the files of one version, never changed
//! versions/NAME.new/    a version that is being copied, or NAME.new.2
//! current            -> versions/NAME
//! ```
//!
//! The name of a version contains the checksum of its manifest. Only directories
//! whose name and manifest belong together are deleted, and in there only the
//! files that are as the manifest says. A link to a directory is no version.

use std::{
    fs::{self, TryLockError},
    io::{self, ErrorKind},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use crate::{
    Error,
    disk::{Disk, HeldLock, PLAIN},
    manifest::{MANIFEST, Manifest, is_lower_hex, is_program, is_version, version_name},
    ownership::{
        LONGEST_TEXT, exists, is_directory, is_file_with, is_incomplete, is_link_to,
        open_directory, read_text, record_of,
    },
    running,
};

pub(crate) const VERSIONS: &str = "versions";
const UNFINISHED: &str = ".new";

pub(crate) struct Versions<'a> {
    pub root: PathBuf,
    pub disk: &'a Disk,
}

/// What became of a version that nobody needs.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Removal {
    Done,
    /// With the processes that are known.
    InUse(Vec<u32>),
    /// Something in there is not from this installer. With its names, unless
    /// nothing in there can be told from files of somebody else.
    Left(Vec<String>),
    /// The same, and these processes and maybe others run it.
    LeftInUse(Vec<u32>),
    /// With the reason.
    Failed(String),
}

/// A process that runs a program of this installation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Running {
    pub process: u32,
    pub version: String,
}

impl Versions<'_> {
    pub fn directory(&self) -> PathBuf {
        self.root.join(VERSIONS)
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.directory().join(name)
    }

    pub fn current_link(&self) -> PathBuf {
        self.root.join("current")
    }

    fn unfinished_link(&self) -> PathBuf {
        self.root.join("current.new")
    }

    /// Refuses something of somebody else in the places that a change needs.
    /// Returns the name of the active version, or `None` if nothing is installed.
    pub fn check(&self) -> Result<Option<String>, Error> {
        let directory = self.directory();
        // Behind a link, everything in there belongs to somebody else.
        if exists(&directory) && !is_directory(&directory) {
            return Err(Error::Unexpected(directory));
        }
        let unfinished = self.unfinished_link();
        if exists(&unfinished) && !is_own_link(&unfinished) {
            return Err(Error::Unexpected(unfinished));
        }
        self.current()
    }

    /// The name of the active version, or `None` if nothing is installed.
    pub fn current(&self) -> Result<Option<String>, Error> {
        let link = self.current_link();
        match fs::read_link(&link) {
            Ok(target) => match version_in(&target) {
                Some(name) => Ok(Some(name.to_owned())),
                None => Err(Error::Unexpected(link)),
            },
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) if error.kind() == ErrorKind::InvalidInput => Err(Error::Unexpected(link)),
            Err(error) => Err(Error::disk("read", link, error)),
        }
    }

    /// Creates the directory for the files of a version, with its manifest.
    pub fn stage(&self, manifest: &Manifest) -> Result<PathBuf, Error> {
        let bytes = manifest.to_bytes();
        let name = format!("{}{UNFINISHED}", version_name(manifest, &bytes));
        // The one of the release can have been shorter, without the line breaks.
        if bytes.len() as u64 > LONGEST_TEXT {
            let problem = io::Error::other("it is too long");
            return Err(Error::disk(
                "write",
                self.path(&name).join(MANIFEST),
                problem,
            ));
        }
        self.disk.create_directories(&self.directory())?;
        // Something of somebody else or a program that hangs can have kept the
        // directory of an earlier attempt.
        let path = with_counts(&name)
            .map(|name| self.path(&name))
            .find(|path| !exists(path))
            .ok_or_else(|| Error::Unexpected(self.directory()))?;
        self.disk.create_directory(&path)?;
        // First, so that an interrupted installation can be told from files of
        // somebody else.
        self.disk.write_text(&path.join(MANIFEST), &bytes, PLAIN)?;
        // Otherwise a power failure could leave programs without it.
        self.disk.sync_directory(&path)?;
        Ok(path)
    }

    /// Puts a complete version in its place and returns its name. An intact one
    /// with the same content is used instead.
    pub fn add(&self, staged: &Path) -> Result<String, Error> {
        self.disk.sync_directory(staged)?;
        let name = staged.file_name().unwrap_or_default().to_string_lossy();
        let name = name
            .rsplit_once(UNFINISHED)
            .map_or(&*name, |(name, _)| name);
        // A damaged version may be the active one, so it stays where it is.
        let current = self.current()?;
        for name in with_counts(name) {
            let path = self.path(&name);
            if !exists(&path) {
                // It would be active at once, before its last check.
                if current.as_ref() == Some(&name) {
                    continue;
                }
                self.disk.rename(staged, &path)?;
            } else if self.verify(&name).is_err() {
                continue;
            }
            self.disk.sync_directory(&self.directory())?;
            return Ok(name);
        }
        Err(Error::Unexpected(self.directory()))
    }

    /// Reads the manifest of a version and compares all files with it.
    pub fn verify(&self, name: &str) -> Result<Manifest, Error> {
        let directory = self.path(name);
        let manifest = read_manifest(&directory)?;
        let damaged = |problem: String| Error::Damaged {
            version: name.to_owned(),
            problem,
        };
        for (file, record) in &manifest.files {
            let path = directory.join(file);
            let mode = match path.symlink_metadata() {
                Ok(found) if found.is_file() => found.permissions().mode(),
                _ => return Err(damaged(format!("{file} is missing"))),
            };
            if is_program(file) && mode & 0o500 != 0o500 {
                return Err(damaged(format!("{file} is not executable")));
            }
            let found = record_of(&path).map_err(|error| Error::disk("read", &path, error))?;
            if found != *record {
                return Err(damaged(format!("{file} was changed")));
            }
        }
        Ok(manifest)
    }

    /// Makes a version the active one. Only without an error, nothing needs the
    /// version before any more.
    pub fn activate(&self, name: &str) -> Result<(), Error> {
        let target = Path::new(VERSIONS).join(name);
        self.disk.replace_link(
            &target,
            &self.current_link(),
            &self.unfinished_link(),
            is_own_link,
        )?;
        self.disk.sync_directory(&self.root).map_err(|error| {
            error.after(format!(
                "{name} is active, which may be undone by a power failure"
            ))
        })?;
        if self
            .current()
            .is_ok_and(|current| current.as_deref() == Some(name))
        {
            Ok(())
        } else {
            let error = Error::Unexpected(self.current_link());
            Err(error.after(format!("{name} was made active")))
        }
    }

    /// Removes every version that is neither active nor used by a running
    /// program. Returns what is still there. One that cannot be removed does not
    /// keep the others.
    pub fn prune(&self) -> Result<Vec<(String, Removal)>, Error> {
        self.prune_except(|_| false)
    }

    /// The same, but does not touch those that `is_kept` accepts.
    pub fn prune_except(
        &self,
        is_kept: impl Fn(&str) -> bool,
    ) -> Result<Vec<(String, Removal)>, Error> {
        self.disk.remove(&self.unfinished_link(), is_own_link)?;
        // Otherwise a power failure could bring back a link to a version that
        // is deleted here.
        self.disk.sync_directory(&self.root)?;
        let current = self.current()?;
        let mut left = Vec::new();
        for name in self.names()? {
            if current.as_ref() != Some(&name) && !is_kept(&name) {
                match self.remove(&name) {
                    Ok(Removal::Done) => {}
                    Ok(removal) => left.push((name, removal)),
                    Err(error) => left.push((name, Removal::Failed(error.to_string()))),
                }
            }
        }
        Ok(left)
    }

    /// Lets no version be active, and removes those that no program uses.
    pub fn remove_all(&self) -> Result<Vec<(String, Removal)>, Error> {
        let current = self.current_link();
        if !self.disk.remove(&current, is_own_link)? {
            return Err(Error::Unexpected(current));
        }
        // Now no program can be started any more, so whoever is not found by
        // this does not exist.
        self.prune()
    }

    /// The names in the directory that this installer can have given.
    pub fn names(&self) -> Result<Vec<String>, Error> {
        let directory = self.directory();
        let read = |source| Error::disk("read", &directory, source);
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(read(error)),
        };
        let mut names = Vec::new();
        for entry in entries {
            let name = entry.map_err(read)?.file_name().into_string();
            let is_own =
                |name: &String| is_version_name(name, |rest| is_count(rest) || is_unfinished(rest));
            names.extend(name.ok().filter(is_own));
        }
        names.sort();
        Ok(names)
    }

    /// Removes the files of a version and then its directory.
    fn remove(&self, name: &str) -> Result<Removal, Error> {
        let directory = self.path(name);
        if !is_directory(&directory) {
            return Ok(Removal::Left(Vec::new()));
        }
        // Held until the end, so that a program that starts now waits.
        let lock = self.lock_for_removal(name);
        let processes: Vec<_> = self
            .running()?
            .into_iter()
            .filter(|running| running.version == name)
            .map(|running| running.process)
            .collect();
        let is_used = matches!(lock, Ok(None)) || !processes.is_empty();
        let manifest_path = directory.join(MANIFEST);
        match read_manifest(&directory) {
            Ok(_) if is_used => return Ok(Removal::InUse(processes)),
            Err(_) if is_used => return Ok(Removal::LeftInUse(processes)),
            Ok(manifest) => {
                if let Err(error) = lock {
                    return Err(Error::disk("lock", &directory, error));
                }
                // Only an unfinished version has files that are not complete.
                let is_unfinished = is_unfinished_version(name);
                for (file, record) in &manifest.files {
                    self.disk.remove(&directory.join(file), |path| {
                        is_file_with(path, record) || is_unfinished && is_incomplete(path)
                    })?;
                }
                // The manifest comes last, because it proves whose files these
                // are if this is interrupted.
                self.disk.sync_directory(&directory)?;
                self.disk
                    .remove(&manifest_path, |_| read_manifest(&directory).is_ok())?;
            }
            Err(_) if self.is_remnant(name) => {
                self.disk.remove(&manifest_path, is_incomplete)?;
            }
            Err(_) => return Ok(Removal::Left(Vec::new())),
        }
        Ok(if self.disk.remove_empty(&directory)? {
            Removal::Done
        } else {
            Removal::Left(names_in(&directory).unwrap_or_default())
        })
    }

    /// Whether the content of a directory proves that this installer created it.
    pub fn is_own(&self, name: &str) -> bool {
        read_manifest(&self.path(name)).is_ok() || self.is_remnant(name)
    }

    /// The names of the versions that an installation completed.
    pub fn complete(&self) -> Result<Vec<String>, Error> {
        let mut names = self.names()?;
        names
            .retain(|name| !is_unfinished_version(name) && read_manifest(&self.path(name)).is_ok());
        Ok(names)
    }

    /// Whether this can be what is left if an installer is killed while it writes
    /// the manifest, or before it removes the empty directory.
    fn is_remnant(&self, name: &str) -> bool {
        let directory = self.path(name);
        is_directory(&directory)
            && names_in(&directory).is_ok_and(|names| match names.as_slice() {
                [] => true,
                [file] => {
                    file == MANIFEST
                        && is_unfinished_version(name)
                        && is_incomplete(&directory.join(file))
                }
                _ => false,
            })
    }

    /// The processes of this user that run a program of any version, without
    /// this one.
    ///
    /// Linux does not tell this about a program with special rights. Such a
    /// program is found through [`crate::keep_version_in_use`].
    pub fn running(&self) -> Result<Vec<Running>, Error> {
        let Ok(directory) = self.directory().canonicalize() else {
            return Ok(Vec::new());
        };
        let read = |source| Error::disk("read", "/proc", source);
        let mut running = Vec::new();
        for entry in fs::read_dir("/proc").map_err(read)? {
            let entry = entry.map_err(read)?;
            let process = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok());
            let Some(process) = process.filter(|process| *process != std::process::id()) else {
                continue;
            };
            let version = fs::read_link(entry.path().join("exe"))
                .ok()
                .and_then(|program| {
                    let inside = program.strip_prefix(&directory).ok()?.iter().next()?;
                    Some(inside.to_string_lossy().into_owned())
                });
            running.extend(version.map(|version| Running { process, version }));
        }
        Ok(running)
    }

    /// Refuses to go on while a program of any version runs.
    pub fn check_nothing_runs(&self) -> Result<(), Error> {
        let running = self.running()?;
        let hidden = self.hidden(&running)?;
        if running.is_empty() && hidden.is_empty() {
            return Ok(());
        }
        Err(Error::Running {
            processes: running.iter().map(|running| running.process).collect(),
            hidden: hidden.iter().map(|name| self.path(name)).collect(),
        })
    }

    /// The versions that a program holds which is not among the known ones. This
    /// program does not count.
    pub fn hidden(&self, known: &[Running]) -> Result<Vec<String>, Error> {
        let mut names = self.names()?;
        names.retain(|name| {
            !known.iter().any(|running| running.version == *name)
                && !running::is_held_here(&self.path(name))
                && self.is_held(name)
        });
        Ok(names)
    }

    /// Whether a program holds a version.
    fn is_held(&self, name: &str) -> bool {
        // Programs share the lock. An installer that deletes the version does not.
        matches!(self.lock_for_removal(name), Ok(None))
            && running::lock_version(&self.path(name)).is_ok()
    }

    /// Locks a version against programs that start. `None` if one holds it.
    fn lock_for_removal(&self, name: &str) -> io::Result<Option<HeldLock>> {
        let lock = HeldLock(open_directory(&self.path(name))?);
        // Somebody who only looks at the version has the lock for a moment.
        for _ in 0..20 {
            match lock.0.try_lock() {
                Ok(()) => return Ok(Some(lock)),
                Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(10)),
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
        Ok(None)
    }
}

/// Reads the manifest in the directory of a version, whose name proves that it
/// is unchanged.
pub(crate) fn read_manifest(directory: &Path) -> Result<Manifest, Error> {
    let name = directory.file_name().unwrap_or_default().to_string_lossy();
    let damaged = |problem: String| Error::Damaged {
        version: name.clone().into_owned(),
        problem,
    };
    if !is_directory(directory) {
        return Err(damaged("it is not a directory".to_owned()));
    }
    let bytes = read_text(&directory.join(MANIFEST))
        .map_err(|error| damaged(format!("{MANIFEST} cannot be read: {error}")))?;
    let manifest = Manifest::from_bytes(&bytes).map_err(|error| damaged(error.to_string()))?;
    let is_its_name = name
        .strip_prefix(&version_name(&manifest, &bytes))
        .is_some_and(|rest| is_count(rest) || is_unfinished(rest));
    if is_its_name {
        Ok(manifest)
    } else {
        Err(damaged(format!("{MANIFEST} was changed")))
    }
}

/// Whether a directory with this name was given it by [`version_name`]. `rest`
/// says what may follow.
pub(crate) fn is_version_name(name: &str, rest: impl Fn(&str) -> bool) -> bool {
    let digits = |text: &str| text.len() == 12 && is_lower_hex(text);
    let mut parts = name.rsplitn(3, '-');
    let (Some(end), Some(commit), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let (checksum, end) = end.split_at_checked(12).unwrap_or((end, ""));
    digits(checksum) && digits(commit) && is_version(version) && rest(end)
}

/// The version and the first digits of the commit in the name of a version, which
/// are known even if its files are damaged.
pub(crate) fn parts_of_name(name: &str) -> (&str, &str) {
    let mut parts = name.rsplitn(3, '-').skip(1);
    let commit = parts.next().unwrap_or_default();
    (parts.next().unwrap_or_default(), commit)
}

/// The version that a link with this target leads to.
fn version_in(target: &Path) -> Option<&str> {
    let name = target.strip_prefix(VERSIONS).ok()?.to_str()?;
    is_version_name(name, is_count).then_some(name)
}

fn is_own_link(link: &Path) -> bool {
    is_link_to(link, |target| version_in(target).is_some())
}

/// Whether this follows the name of a version that has the content of another.
pub(crate) fn is_count(rest: &str) -> bool {
    rest.is_empty()
        || rest
            .strip_prefix('.')
            .is_some_and(|count| count.parse::<u32>().is_ok())
}

/// Whether this follows the name of a version that is not complete.
fn is_unfinished(rest: &str) -> bool {
    rest.strip_prefix(UNFINISHED).is_some_and(is_count)
}

pub(crate) fn is_unfinished_version(name: &str) -> bool {
    is_version_name(name, is_unfinished)
}

/// The name itself, and then the same with a count, see [`is_count`].
fn with_counts(name: &str) -> impl Iterator<Item = String> {
    let counted = (2..=u32::MAX).map(move |count| format!("{name}.{count}"));
    [name.to_owned()].into_iter().chain(counted)
}

fn names_in(directory: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(directory)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}
