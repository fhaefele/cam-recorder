//! The names that the operator calls, and whom they belong to.

use std::{
    collections::BTreeSet,
    env,
    ffi::OsStr,
    fmt, fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use crate::{
    Error,
    disk::Disk,
    error::quoted,
    manifest::{CAMERA_PROGRAM, is_program},
};

/// Whom a command belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Owner {
    /// The name is free.
    Nobody,
    ThisInstallation,
    /// Something that the installer never replaces, described for people.
    Other(String),
}

impl fmt::Display for Owner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nobody => f.write_str("nobody"),
            Self::ThisInstallation => f.write_str("this installation"),
            Self::Other(description) => f.write_str(description),
        }
    }
}

/// The directory with the commands, which other programs use as well.
pub(crate) struct Commands<'a> {
    pub directory: PathBuf,
    /// The link that always leads to the active version.
    pub current: PathBuf,
    pub disk: &'a Disk,
    /// Whether the commands of this installation are there, so that no other
    /// directory can be chosen.
    pub is_used: bool,
}

impl Commands<'_> {
    pub fn path(&self, name: impl AsRef<Path>) -> PathBuf {
        self.directory.join(name)
    }

    pub fn owner(&self, name: &OsStr) -> Result<Owner, Error> {
        let path = self.path(name);
        let kind = match path.symlink_metadata() {
            Ok(found) => found.file_type(),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Owner::Nobody),
            Err(error) => return Err(Error::disk("examine", path, error)),
        };
        if !kind.is_symlink() {
            let kind = if kind.is_dir() { "directory" } else { "file" };
            return Ok(Owner::Other(format!("another program, it is a {kind}")));
        }
        let target = fs::read_link(&path).map_err(|error| Error::disk("examine", &path, error))?;
        if target == self.current.join(name) {
            return Ok(Owner::ThisInstallation);
        }
        if let Some(root) = root_of(&target, name) {
            // The home directory can have more than one path.
            let own = self
                .current
                .parent()
                .and_then(|own| own.canonicalize().ok());
            return Ok(if own.is_some() && root.canonicalize().ok() == own {
                Owner::ThisInstallation
            } else {
                let missing = if root.exists() {
                    ""
                } else {
                    ", which is missing"
                };
                Owner::Other(format!(
                    "another installation of cam-recorder in {}{missing}",
                    root.display()
                ))
            });
        }
        let description = format!("another program, it is a link to {}", target.display());
        let Ok(program) = path.canonicalize() else {
            return Ok(Owner::Other(format!("{description}, which is missing")));
        };
        let tool = program
            .ancestors()
            .find(|directory| directory.join("uv-receipt.toml").is_file());
        Ok(Owner::Other(match tool {
            Some(tool) => format!("the tool that uv installed in {}", tool.display()),
            None => description,
        }))
    }

    /// Whether this installation has the name. Refuses the name of somebody else.
    pub fn is_own(&self, name: &str) -> Result<bool, Error> {
        match self.owner(OsStr::new(name))? {
            Owner::Nobody => Ok(false),
            Owner::ThisInstallation => Ok(true),
            owner @ Owner::Other(_) => Err(Error::ForeignCommand {
                path: self.path(name),
                owner,
                is_installed: self.is_used,
            }),
        }
    }

    /// Refuses names that belong to somebody else.
    pub fn check<'n>(&self, names: impl IntoIterator<Item = &'n str>) -> Result<(), Error> {
        names
            .into_iter()
            .try_for_each(|name| self.is_own(name).map(drop))
    }

    /// Creates the commands whose names are free, and returns their paths. If one
    /// fails or belongs to somebody else by now, none is created.
    pub fn create_missing<'n>(
        &self,
        names: impl IntoIterator<Item = &'n str>,
    ) -> Result<Vec<PathBuf>, Error> {
        self.disk.create_directories(&self.directory)?;
        let mut created = Vec::new();
        let result = names
            .into_iter()
            .try_for_each(|name| {
                if !self.is_own(name)? {
                    let path = self.path(name);
                    self.disk.create_link(&self.current.join(name), &path)?;
                    created.push(path);
                }
                Ok(())
            })
            .and_then(|()| self.disk.sync_directory(&self.directory));
        match result {
            Ok(()) => Ok(created),
            Err(error) => Err(self.take_back(&created, error)),
        }
    }

    /// Removes commands that were created for a change that failed with an error.
    /// Adds to the error which of them are still there.
    pub fn take_back(&self, created: &[PathBuf], error: Error) -> Error {
        if created.is_empty() {
            return error;
        }
        let (mut replaced, mut left) = (Vec::new(), Vec::new());
        for path in created {
            match self.disk.remove(path, |path| self.is_link_of_this(path)) {
                Ok(true) => {}
                Ok(false) => replaced.push(path.clone()),
                Err(_) => left.push(path.clone()),
            }
        }
        // Before the settings go, which know where these commands were. The first
        // error is more important than one here.
        let _ = self.disk.sync_directory(&self.directory);
        if replaced.is_empty() && left.is_empty() {
            return error;
        }
        Error::NotTakenBack {
            replaced,
            left,
            source: Box::new(error),
        }
    }

    /// Whether this installer created a command, by its name and where it leads.
    fn is_link_of_this(&self, path: &Path) -> bool {
        self.find_link_of_this(path).unwrap_or(false)
    }

    /// The same, but fails if that cannot be known.
    fn find_link_of_this(&self, path: &Path) -> Result<bool, Error> {
        let name = path.file_name().unwrap_or_default();
        let is_command = name
            .to_str()
            .is_some_and(|name| is_program(name) && name != CAMERA_PROGRAM);
        Ok(is_command && self.owner(name)? == Owner::ThisInstallation)
    }

    /// The commands of this installation that exist. Fails if they cannot be told
    /// from others.
    pub fn own(&self) -> Result<Vec<PathBuf>, Error> {
        let read = |source| Error::disk("read", &self.directory, source);
        let entries = match fs::read_dir(&self.directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(read(error)),
        };
        let mut own = Vec::new();
        for entry in entries {
            let path = entry.map_err(read)?.path();
            if self.find_link_of_this(&path)? {
                own.push(path);
            }
        }
        own.sort();
        Ok(own)
    }

    /// Removes the commands of this installation except those in `kept`.
    pub fn remove_except(&self, kept: &BTreeSet<&str>) -> Result<(), Error> {
        for path in self.own()? {
            let name = path.file_name().and_then(OsStr::to_str);
            if !name.is_some_and(|name| kept.contains(name)) {
                self.disk.remove(&path, |path| self.is_link_of_this(path))?;
            }
        }
        if self.directory.is_dir() {
            self.disk.sync_directory(&self.directory)?;
        }
        Ok(())
    }

    /// Says why the shell would not find a command of this installation.
    pub fn hidden(&self, name: &str) -> Option<String> {
        let own = self.path(name);
        let search = env::var_os("PATH").unwrap_or_default();
        let is_searched = env::split_paths(&search).any(|found| is_same(&found, &self.directory));
        let first = first_program(name);
        match first {
            Some(first) if first == own => None,
            // The same directory under another name.
            Some(first) if first.canonicalize().ok() == own.canonicalize().ok() => None,
            Some(first) if !is_searched => Some(format!(
                "{} is not in PATH, so the shell finds {} instead",
                self.directory.display(),
                first.display()
            )),
            Some(first) => Some(format!(
                "the shell finds {} before {}",
                first.display(),
                own.display()
            )),
            None => Some(format!(
                "{} is not in PATH, so the shell does not find {name}",
                self.directory.display()
            )),
        }
    }
}

/// Recommend the short command only if the shell would run this executable.
pub(crate) fn invocation(name: &str, executable: &Path) -> String {
    if first_program(name).is_some_and(|first| is_same(&first, executable)) {
        name.to_owned()
    } else {
        quoted(executable)
    }
}

/// The first executable the shell can find, without starting it.
fn first_program(name: &str) -> Option<PathBuf> {
    use rustix::fs::{Access, access};
    env::split_paths(&env::var_os("PATH")?)
        .map(|directory| directory.join(name))
        .find(|path| path.is_file() && access(path, Access::EXEC_OK).is_ok())
}

/// Whether two paths lead to the same file or directory.
pub(crate) fn is_same(one: &Path, other: &Path) -> bool {
    one == other
        || one
            .canonicalize()
            .is_ok_and(|one| other.canonicalize().is_ok_and(|other| one == other))
}

/// The installation that a link with this target leads to, if it is one. No
/// installer creates a relative link.
fn root_of<'t>(target: &'t Path, name: &OsStr) -> Option<&'t Path> {
    if !target.is_absolute() {
        return None;
    }
    let current = target.parent()?;
    let is_command = target.file_name() == Some(name) && current.file_name()? == "current";
    let root = current.parent()?;
    (is_command && root.file_name()? == crate::installation::DIRECTORY).then_some(root)
}
