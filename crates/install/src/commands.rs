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
    disk::{Disk, PROGRAMS, is_unfinished},
};

/// Whom a command belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Owner {
    /// The name is free.
    Nobody,
    ThisInstallation,
    /// The Python recorder that uv installed in this directory.
    Python(PathBuf),
    /// Something that the installer never replaces.
    Other(String),
}

impl fmt::Display for Owner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nobody => f.write_str("nobody"),
            Self::ThisInstallation => f.write_str("this installation"),
            Self::Python(directory) => write!(
                f,
                "the Python recorder that uv installed in {}",
                directory.display()
            ),
            Self::Other(description) => f.write_str(description),
        }
    }
}

/// The directory with the commands, which other programs use as well.
#[derive(Clone)]
pub(crate) struct Commands {
    pub directory: PathBuf,
    /// The link that always leads to the active version.
    pub current: PathBuf,
    /// Keeps the links of the Python recorder while its names are used here.
    pub python: PathBuf,
    pub disk: Disk,
}

impl Commands {
    pub fn path(&self, name: impl AsRef<Path>) -> PathBuf {
        self.directory.join(name)
    }

    fn target(&self, name: impl AsRef<Path>) -> PathBuf {
        self.current.join(PROGRAMS).join(name)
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
        if target == self.target(name) {
            return Ok(Owner::ThisInstallation);
        }
        let own_end = Path::new("current").join(PROGRAMS).join(name);
        if let Some(root) = target
            .ends_with(&own_end)
            .then(|| target.ancestors().nth(own_end.iter().count()))
            .flatten()
        {
            return Ok(Owner::Other(format!(
                "another installation of cam-recorder in {}",
                root.display()
            )));
        }
        let description = format!("another program, it is a link to {}", target.display());
        let Ok(program) = path.canonicalize() else {
            return Ok(Owner::Other(format!("{description}, which is missing")));
        };
        let tool = program
            .ancestors()
            .find(|directory| directory.join("uv-receipt.toml").is_file());
        Ok(match tool {
            Some(tool) if is_recorder(tool) => Owner::Python(tool.to_owned()),
            Some(tool) => Owner::Other(format!("the uv tool in {}", tool.display())),
            None => Owner::Other(description),
        })
    }

    /// Refuses names that belong to somebody else.
    pub fn check<'a>(
        &self,
        names: impl IntoIterator<Item = &'a str>,
        replace_python: bool,
    ) -> Result<(), Error> {
        for name in names {
            match self.owner(OsStr::new(name))? {
                Owner::Nobody | Owner::ThisInstallation => {}
                Owner::Python(_) if replace_python => {}
                owner => {
                    return Err(Error::ForeignCommand {
                        path: self.path(name),
                        owner,
                    });
                }
            }
        }
        Ok(())
    }

    /// Creates the commands whose names are free. If one fails, none is created.
    pub fn create_missing<'a>(
        &self,
        names: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), Error> {
        self.disk.create_directories(&self.directory)?;
        let mut created = Vec::new();
        let result = names.into_iter().try_for_each(|name| {
            if self.owner(OsStr::new(name))? == Owner::Nobody {
                let path = self.path(name);
                self.disk.create_link(&self.target(name), &path)?;
                created.push(path);
            }
            Ok(())
        });
        let result = result.and_then(|()| self.disk.sync_directory(&self.directory));
        if result.is_err() {
            for path in created {
                let _ = self.disk.remove_file(&path);
            }
        }
        result
    }

    /// Takes the names over that the Python recorder has.
    pub fn replace_python<'a>(
        &self,
        names: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), Error> {
        for name in names {
            if !matches!(self.owner(OsStr::new(name))?, Owner::Python(_)) {
                continue;
            }
            let path = self.path(name);
            let target =
                fs::read_link(&path).map_err(|error| Error::disk("examine", &path, error))?;
            self.disk.create_directories(&self.python)?;
            // A relative link would lead elsewhere from there.
            let target = self.directory.join(target);
            self.disk.replace_link(&target, &self.python.join(name))?;
            self.disk.sync_directory(&self.python)?;
            self.disk.replace_link(&self.target(name), &path)?;
        }
        self.disk.sync_directory(&self.directory)
    }

    /// The commands of the Python recorder that were replaced, with the
    /// programs that they led to.
    fn replaced(&self) -> Result<Vec<(PathBuf, PathBuf)>, Error> {
        let read = |source| Error::disk("read", &self.python, source);
        let entries = match fs::read_dir(&self.python) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(read(error)),
        };
        let mut replaced = Vec::new();
        for entry in entries {
            let entry = entry.map_err(read)?;
            if entry.file_name().to_str().is_some_and(is_unfinished) {
                continue;
            }
            let target =
                fs::read_link(entry.path()).map_err(|_| Error::Unexpected(entry.path()))?;
            replaced.push((entry.file_name().into(), target));
        }
        replaced.sort();
        Ok(replaced)
    }

    /// Gives the commands of the Python recorder back.
    pub fn restore_python(&self) -> Result<(), Error> {
        let replaced = self.replaced()?;
        if replaced.is_empty() {
            return Err(Error::NoPythonRecorder);
        }
        for (name, program) in &replaced {
            if !program.is_file() {
                return Err(Error::PythonRecorderGone(program.clone()));
            }
            if let owner @ Owner::Other(_) = self.owner(name.as_os_str())? {
                return Err(Error::ForeignCommand {
                    path: self.path(name),
                    owner,
                });
            }
        }
        self.disk.create_directories(&self.directory)?;
        let mut is_changed = false;
        let result = replaced
            .iter()
            .try_for_each(|(name, program)| {
                if !matches!(self.owner(name.as_os_str())?, Owner::Python(_)) {
                    self.disk.replace_link(program, &self.path(name))?;
                    is_changed = true;
                }
                Ok(())
            })
            .and_then(|()| self.disk.sync_directory(&self.directory));
        result.map_err(|error: Error| {
            if is_changed {
                error.after("some commands start the Python recorder again")
            } else {
                error
            }
        })
    }

    /// Removes the commands of this installation except those in `kept`. A
    /// command that the Python recorder had before is given back to it.
    pub fn remove_except(&self, kept: &BTreeSet<&str>) -> Result<(), Error> {
        let read = |source| Error::disk("read", &self.directory, source);
        let entries = match fs::read_dir(&self.directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(read(error)),
        };
        let replaced = self.replaced()?;
        for entry in entries {
            let entry = entry.map_err(read)?;
            let name = entry.file_name();
            let target = fs::read_link(entry.path()).ok();
            if name.to_str().is_some_and(is_unfinished) && target.is_some() {
                self.disk.remove_file(&entry.path())?;
                continue;
            }
            if name.to_str().is_some_and(|name| kept.contains(name))
                || target != Some(self.target(&name))
            {
                continue;
            }
            let python = replaced
                .iter()
                .find(|(replaced, program)| replaced.as_os_str() == name && program.is_file());
            match python {
                Some((_, program)) => self.disk.replace_link(program, &entry.path())?,
                None => self.disk.remove_file(&entry.path())?,
            }
        }
        self.disk.sync_directory(&self.directory)
    }

    /// Forgets the commands of the Python recorder.
    pub fn forget_python(&self) -> Result<Option<PathBuf>, Error> {
        for (name, _) in self.replaced()? {
            self.disk.remove_file(&self.python.join(name))?;
        }
        self.disk.remove_empty(&self.python)
    }

    /// Says why the shell would not find a command of this installation.
    pub fn hidden(&self, name: &str) -> Option<String> {
        let own = self.path(name);
        let search = env::var_os("PATH").unwrap_or_default();
        let first = env::split_paths(&search)
            .map(|directory| directory.join(name))
            .find(|path| path.is_file());
        match first {
            Some(first) if first == own => None,
            // The same directory under another name.
            Some(first) if first.canonicalize().ok() == own.canonicalize().ok() => None,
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

/// Whether a directory of uv holds the recorder or its viewer.
fn is_recorder(tool: &Path) -> bool {
    tool.file_name()
        .is_some_and(|name| name == "cam-recorder" || name == "cam-recorder-viewer")
}
