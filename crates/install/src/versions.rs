//! The installed versions and the one link that says which of them is active.
//!
//! ```text
//! versions/NAME/                 the files of one version, never changed
//! generations/7/programs      -> ../../versions/NAME
//! generations/7/previous      -> ../../versions/OTHER
//! current                     -> generations/7
//! ```
//!
//! A change creates the next generation and then replaces `current`, so the
//! active and the previous version always change together.

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use crate::{
    Error,
    disk::{Disk, PREVIOUS, PROGRAMS},
    manifest::{MANIFEST, Manifest, Measured, version_name},
};

#[derive(Clone)]
pub(crate) struct Versions {
    pub root: PathBuf,
    pub disk: Disk,
}

/// What `current` leads to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Generation {
    number: u64,
    pub active: String,
    pub previous: Option<String>,
}

impl Versions {
    pub fn directory(&self) -> PathBuf {
        self.root.join("versions")
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.directory().join(name)
    }

    pub fn current_link(&self) -> PathBuf {
        self.root.join("current")
    }

    fn generations(&self) -> PathBuf {
        self.root.join("generations")
    }

    fn generation(&self, number: u64) -> PathBuf {
        self.generations().join(number.to_string())
    }

    /// `None` if nothing is installed.
    pub fn current(&self) -> Result<Option<Generation>, Error> {
        let link = self.current_link();
        let Some(target) = read_link(&link)? else {
            return Ok(None);
        };
        let number = target
            .strip_prefix("generations")
            .ok()
            .and_then(|number| number.to_str()?.parse().ok())
            .ok_or(Error::Unexpected(link))?;
        let version = |name: &str| {
            let link = self.generation(number).join(name);
            read_link(&link)?
                .map(|target| {
                    target
                        .strip_prefix("../../versions")
                        .ok()
                        .and_then(Path::to_str)
                        .filter(|name| !name.contains('/'))
                        .map(str::to_owned)
                        .ok_or(Error::Unexpected(link))
                })
                .transpose()
        };
        Ok(Some(Generation {
            number,
            active: version(PROGRAMS)?
                .ok_or_else(|| Error::Unexpected(self.generation(number)))?,
            previous: version(PREVIOUS)?,
        }))
    }

    /// Puts a complete version in its place and returns its name. An intact one
    /// with the same content is used instead.
    pub fn add(&self, staged: &Path, manifest: &Manifest) -> Result<String, Error> {
        let bytes = manifest.to_bytes();
        let written = self
            .disk
            .write_new(&staged.join(MANIFEST), &mut bytes.as_slice(), false);
        written.map_err(|error| match error {
            crate::disk::CopyError::Disk(error) => error,
            crate::disk::CopyError::Source(error) => Error::disk("write", staged, error),
        })?;
        self.disk.sync_directory(staged)?;
        self.disk.create_directories(&self.directory())?;
        let name = version_name(manifest, &bytes);
        // A damaged version may be the active one, so it stays where it is.
        let names = (2..).map(|count| format!("{name}.{count}"));
        for name in [name.clone()].into_iter().chain(names) {
            let path = self.path(&name);
            if path.symlink_metadata().is_err() {
                self.disk.rename(staged, &path)?;
            } else if self.verify(&name).is_err() {
                continue;
            }
            self.disk.sync_directory(&self.directory())?;
            return Ok(name);
        }
        unreachable!("there are more numbers than directories")
    }

    /// Reads the manifest of a version and compares all files with it.
    pub fn verify(&self, name: &str) -> Result<Manifest, Error> {
        let manifest = self.manifest(name)?;
        let damaged = |problem: String| Error::Damaged {
            version: name.to_owned(),
            problem,
        };
        for (file, record) in &manifest.files {
            let path = self.path(name).join(file);
            let is_file = path.symlink_metadata().is_ok_and(|found| found.is_file());
            if !is_file {
                return Err(damaged(format!("{file} is missing")));
            }
            let read = || {
                let mut content = Measured::new(fs::File::open(&path)?);
                std::io::copy(&mut content, &mut std::io::sink())?;
                Ok(content.finish())
            };
            if read().map_err(|error| Error::disk("read", &path, error))? != *record {
                return Err(damaged(format!("{file} was changed")));
            }
        }
        Ok(manifest)
    }

    /// Reads the manifest of a version, whose name proves that it is unchanged.
    pub fn manifest(&self, name: &str) -> Result<Manifest, Error> {
        read_manifest(&self.path(name), name)
    }

    /// Lets `current` lead to another pair of versions.
    pub fn activate(
        &self,
        before: Option<&Generation>,
        active: &str,
        previous: Option<&str>,
    ) -> Result<(), Error> {
        self.disk.create_directories(&self.generations())?;
        // One that was never activated has a higher number than the current one.
        let highest = self.numbers()?.into_iter().max();
        let number = highest.max(before.map(|before| before.number)).unwrap_or(0) + 1;
        let new = self.generation(number);
        let version = |name: &str| Path::new("../../versions").join(name);
        self.disk.create_directory(&new)?;
        self.disk.create_link(&version(active), &new.join(PROGRAMS))?;
        if let Some(previous) = previous {
            self.disk
                .create_link(&version(previous), &new.join(PREVIOUS))?;
        }
        self.disk.sync_directory(&new)?;
        self.disk.sync_directory(&self.generations())?;
        let target = Path::new("generations").join(number.to_string());
        self.disk.replace_link(&target, &self.current_link())?;
        self.disk.sync_directory(&self.root).map_err(|error| {
            error.after(format!(
                "{active} is active, which may be undone by a power failure"
            ))
        })
    }

    fn numbers(&self) -> Result<Vec<u64>, Error> {
        let names = names(&self.generations())?;
        Ok(names.iter().filter_map(|name| name.parse().ok()).collect())
    }

    /// Removes everything that is neither active nor previous nor used by a
    /// running program. Returns what could not be removed.
    ///
    /// The generation `before` stays, because a program may be starting through
    /// it right now.
    pub fn prune(&self, before: Option<&Generation>) -> Result<Vec<PathBuf>, Error> {
        let current = self.current()?;
        let kept: Vec<_> = current.iter().chain(before).collect();
        let running = self.running()?;
        let mut left = Vec::new();
        for number in self.numbers()? {
            if kept.iter().all(|kept| kept.number != number) {
                left.extend(self.disk.remove_own(&self.generation(number))?);
            }
        }
        for name in names(&self.directory())? {
            let is_needed = current
                .iter()
                .any(|kept| kept.active == name || kept.previous.as_ref() == Some(&name))
                || running.iter().any(|running| running.version == name);
            if !is_needed {
                left.extend(self.disk.remove_own(&self.path(&name))?);
            }
        }
        Ok(left)
    }

    /// The programs of all versions that are running, without this one.
    ///
    /// Linux only tells this about the processes of the same user.
    pub fn running(&self) -> Result<Vec<Running>, Error> {
        let Ok(directory) = self.directory().canonicalize() else {
            return Ok(Vec::new());
        };
        let read = |source| Error::disk("read", "/proc", source);
        let mut running = Vec::new();
        for entry in fs::read_dir("/proc").map_err(read)? {
            let entry = entry.map_err(read)?;
            let process = entry.file_name().to_str().and_then(|name| name.parse().ok());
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

    /// Removes all versions. Returns what could not be removed.
    pub fn remove_all(&self) -> Result<Vec<PathBuf>, Error> {
        self.disk.remove_file(&self.current_link())?;
        self.disk.sync_directory(&self.root)?;
        let mut left = Vec::new();
        for number in self.numbers()? {
            left.extend(self.disk.remove_own(&self.generation(number))?);
        }
        for name in names(&self.directory())? {
            left.extend(self.disk.remove_own(&self.path(&name))?);
        }
        for directory in [self.generations(), self.directory()] {
            if self.disk.remove_empty(&directory)?.is_some() && left.is_empty() {
                left.push(directory);
            }
        }
        Ok(left)
    }
}

/// A process that runs a program of this installation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Running {
    pub process: u32,
    pub version: String,
}

/// Reads the manifest in the directory of the version `name`.
pub(crate) fn read_manifest(directory: &Path, name: &str) -> Result<Manifest, Error> {
    let damaged = |problem: String| Error::Damaged {
        version: name.to_owned(),
        problem,
    };
    let bytes = fs::read(directory.join(MANIFEST))
        .map_err(|error| damaged(format!("{MANIFEST} cannot be read: {error}")))?;
    let manifest =
        Manifest::from_bytes(&bytes).map_err(|error| damaged(error.to_string()))?;
    let expected = version_name(&manifest, &bytes);
    let is_its_name = name.strip_prefix(&expected).is_some_and(|count| {
        count.is_empty()
            || count
                .strip_prefix('.')
                .is_some_and(|count| count.parse::<u32>().is_ok())
    });
    if is_its_name {
        Ok(manifest)
    } else {
        Err(damaged(format!("{MANIFEST} was changed")))
    }
}

fn read_link(link: &Path) -> Result<Option<PathBuf>, Error> {
    match fs::read_link(link) {
        Ok(target) => Ok(Some(target)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) if error.kind() == ErrorKind::InvalidInput => {
            Err(Error::Unexpected(link.to_owned()))
        }
        Err(error) => Err(Error::disk("read", link, error)),
    }
}

/// The names in a directory that may be missing. Names that are not UTF-8 are
/// not from this installer.
fn names(directory: &Path) -> Result<Vec<String>, Error> {
    let read = |source| Error::disk("read", directory, source);
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(read(error)),
    };
    let mut names = Vec::new();
    for entry in entries {
        names.extend(entry.map_err(read)?.file_name().into_string().ok());
    }
    names.sort();
    Ok(names)
}
