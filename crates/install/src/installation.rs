use std::{
    env,
    fs::{File, TryLockError},
    io::ErrorKind,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use crate::{
    Error, Owner, Running,
    commands::Commands,
    disk::{CopyError, Disk},
    manifest::{CAMERA_PROGRAM, Manifest, Measured},
    probe, release,
    versions::Versions,
};

const RECORDER: &str = "cam-recorder";

/// The programs that one user has installed.
#[derive(Clone)]
pub struct Installation {
    versions: Versions,
    commands: Commands,
    disk: Disk,
}

/// What an installation needs to know besides the release.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// The camera program that was built on this computer.
    pub camera_program: Option<PathBuf>,
    /// Allows an update to lose the ability to use cameras.
    pub without_camera_program: bool,
    /// Uses the names that the Python recorder has.
    pub replace_python: bool,
}

/// The state after a change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub active: Option<String>,
    /// The version that a rollback activates.
    pub previous: Option<String>,
    /// What the operator should know about it, one sentence each.
    pub notes: Vec<String>,
}

/// The state of an installation.
#[derive(Debug)]
pub struct Status {
    pub active: Option<Version>,
    pub previous: Option<Version>,
    /// The commands of the active version and whom their names belong to.
    pub commands: Vec<(PathBuf, Owner)>,
    pub running: Vec<Running>,
}

#[derive(Debug)]
pub struct Version {
    pub name: String,
    /// An error if a file is missing or was changed.
    pub manifest: Result<Manifest, Error>,
}

impl Installation {
    /// The installation in the home directory of this user.
    pub fn of_this_user() -> Result<Self, Error> {
        let absolute = |name| {
            env::var_os(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        let home = absolute("HOME").ok_or(Error::NoHome)?;
        let data = absolute("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share"));
        Ok(Self::at(
            &data.join("cam-recorder"),
            &home.join(".local/bin"),
        ))
    }

    /// An installation that keeps its files in `root` and creates its commands in
    /// `commands`. Both paths are absolute.
    pub fn at(root: &Path, commands: &Path) -> Self {
        Self::with_disk(root, commands, Disk::default())
    }

    pub(crate) fn with_disk(root: &Path, commands: &Path, disk: Disk) -> Self {
        let versions = Versions {
            root: root.to_owned(),
            disk: disk.clone(),
        };
        Self {
            commands: Commands {
                directory: commands.to_owned(),
                current: versions.current_link(),
                python: root.join("python"),
                disk: disk.clone(),
            },
            versions,
            disk,
        }
    }

    /// Installs a release, which is an archive or a directory, and makes it the
    /// active version. The one that was active becomes the previous version.
    ///
    /// Programs that are running keep their version until they end.
    pub fn install(&self, release: &Path, options: &Options) -> Result<Change, Error> {
        self.disk.create_directories(&self.versions.root)?;
        let _lock = self.lock()?;
        let staging = self.versions.root.join("staging");
        if let Some(kept) = self.disk.remove_own(&staging)? {
            return Err(Error::Unexpected(kept));
        }
        self.disk.create_directory(&staging)?;
        self.install_from(release, options, &staging)
            .inspect_err(|_| {
                let _ = self.disk.remove_own(&staging);
                let _ = self.versions.prune(None);
            })
    }

    fn install_from(
        &self,
        release: &Path,
        options: &Options,
        staging: &Path,
    ) -> Result<Change, Error> {
        let before = self.versions.current()?;
        let mut manifest = release::copy(&self.disk, release, staging)?;
        for name in manifest.commands() {
            probe::check_command(&staging.join(name), name, &manifest.version)?;
        }
        if let Some(program) = &options.camera_program {
            self.add_camera_program(program, &mut manifest, staging)?;
        }
        if let Some(before) = &before {
            self.check_nothing_is_lost(&before.active, &manifest, options)?;
        }
        self.commands
            .check(manifest.commands(), options.replace_python)?;
        let name = self.versions.add(staging, &manifest)?;
        self.commands.create_missing(manifest.commands())?;
        let is_new = before.as_ref().is_none_or(|before| before.active != name);
        if is_new {
            let previous = before.as_ref().and_then(|before| {
                // Nobody can go back to a damaged version.
                let is_good = self.versions.verify(&before.active).is_ok();
                let previous = if is_good {
                    Some(&before.active)
                } else {
                    before.previous.as_ref()
                };
                previous.filter(|previous| **previous != name)
            });
            self.versions
                .activate(before.as_ref(), &name, previous.map(String::as_str))?;
        }
        let mut change = self.finish(&name, &manifest, before.as_ref())?;
        if !is_new {
            change
                .notes
                .push("this version was already active".to_owned());
        }
        if manifest.commands().any(|name| name == RECORDER) && manifest.camera_program.is_none() {
            change.notes.push(
                "it has no camera program, so it can inspect recordings but not use cameras"
                    .to_owned(),
            );
        }
        Ok(change)
    }

    fn add_camera_program(
        &self,
        program: &Path,
        manifest: &mut Manifest,
        staging: &Path,
    ) -> Result<(), Error> {
        let refuse = |problem: String| Error::OtherCameraProgram {
            path: program.to_owned(),
            problem,
        };
        if !manifest.commands().any(|name| name == RECORDER) {
            return Err(refuse(format!("the release has no {RECORDER}")));
        }
        let unreadable = |error| refuse(format!("it cannot be read: {error}"));
        if !program.metadata().map_err(unreadable)?.is_file() {
            return Err(refuse("it is not a file".to_owned()));
        }
        let mut source = Measured::new(File::open(program).map_err(unreadable)?);
        let copy = staging.join(CAMERA_PROGRAM);
        self.disk
            .write_new(&copy, &mut source, true)
            .map_err(|error| match error {
                CopyError::Source(error) => unreadable(error),
                CopyError::Disk(error) => error,
            })?;
        let built = probe::check_camera_program(&copy, &manifest.version, &manifest.commit)?;
        manifest.camera_program = Some(built);
        manifest
            .files
            .insert(CAMERA_PROGRAM.to_owned(), source.finish());
        Ok(())
    }

    /// Refuses an update after which a program would be missing.
    fn check_nothing_is_lost(
        &self,
        active: &str,
        new: &Manifest,
        options: &Options,
    ) -> Result<(), Error> {
        // An update also repairs a damaged version, whose content is unknown.
        let Ok(old) = self.versions.manifest(active) else {
            return Ok(());
        };
        if let Some(lost) = old.commands().find(|name| !new.files.contains_key(*name)) {
            return Err(Error::MissingProgram(lost.to_owned()));
        }
        if old.camera_program.is_some()
            && new.camera_program.is_none()
            && !options.without_camera_program
        {
            return Err(Error::CameraProgramNeeded);
        }
        Ok(())
    }

    /// Exchanges the active and the previous version.
    pub fn roll_back(&self) -> Result<Change, Error> {
        let _lock = self.lock()?;
        let before = self.versions.current()?.ok_or(Error::NotInstalled)?;
        let previous = before.previous.as_deref().ok_or(Error::NoPreviousVersion)?;
        let manifest = self.check_version(previous)?;
        self.commands.check(manifest.commands(), false)?;
        self.commands.create_missing(manifest.commands())?;
        self.versions
            .activate(Some(&before), previous, Some(&before.active))?;
        self.finish(previous, &manifest, Some(&before))
    }

    /// Gives the commands back to the Python recorder that had them before. The
    /// native versions stay installed.
    pub fn use_python(&self) -> Result<Change, Error> {
        let _lock = self.lock()?;
        self.commands.restore_python()?;
        self.change(vec![
            "the commands start the Python recorder again. `cam-recorder-install use native` \
             changes that"
                .to_owned(),
        ])
    }

    /// Uses the commands for the active native version again.
    pub fn use_native(&self) -> Result<Change, Error> {
        let _lock = self.lock()?;
        let current = self.versions.current()?.ok_or(Error::NotInstalled)?;
        let manifest = self.check_version(&current.active)?;
        self.commands.check(manifest.commands(), true)?;
        self.commands.create_missing(manifest.commands())?;
        self.finish(&current.active, &manifest, Some(&current))
    }

    /// Removes all versions and commands, and gives those of the Python recorder
    /// back. Files that no installer created stay.
    pub fn remove(&self) -> Result<Change, Error> {
        let _lock = self.lock()?;
        let running = self.versions.running()?;
        if !running.is_empty() {
            let processes = running.iter().map(|running| running.process);
            return Err(Error::Running(processes.collect()));
        }
        let partly = |error: Error| error.after("only a part of the installation is removed");
        self.commands
            .remove_except(&Default::default())
            .map_err(partly)?;
        let mut left = self.versions.remove_all().map_err(partly)?;
        let root = &self.versions.root;
        left.extend(
            self.disk
                .remove_own(&root.join("staging"))
                .map_err(partly)?,
        );
        left.extend(self.commands.forget_python().map_err(partly)?);
        // Whoever waits for this file notices that it is gone, see `lock`.
        self.disk.remove_file(&root.join(LOCK)).map_err(partly)?;
        if self.disk.remove_empty(root).map_err(partly)?.is_some() && left.is_empty() {
            left.push(root.clone());
        }
        let notes = left.iter().map(|path| {
            format!(
                "{} contains other files, so it is still there",
                path.display()
            )
        });
        Ok(Change {
            active: None,
            previous: None,
            notes: notes.collect(),
        })
    }

    pub fn status(&self) -> Result<Status, Error> {
        let version = |name: &str| Version {
            name: name.to_owned(),
            manifest: self.versions.verify(name),
        };
        let current = self.versions.current()?;
        let active = current.as_ref().map(|current| version(&current.active));
        let previous = current
            .as_ref()
            .and_then(|current| current.previous.as_deref());
        let mut commands = Vec::new();
        if let Some(Ok(manifest)) = active.as_ref().map(|active| &active.manifest) {
            for name in manifest.commands() {
                commands.push((
                    self.commands.path(name),
                    self.commands.owner(name.as_ref())?,
                ));
            }
        }
        Ok(Status {
            active,
            previous: previous.map(version),
            commands,
            running: self.versions.running()?,
        })
    }

    /// Checks that an installed version is complete and starts.
    fn check_version(&self, name: &str) -> Result<Manifest, Error> {
        let manifest = self.versions.verify(name)?;
        let path = self.versions.path(name);
        for command in manifest.commands() {
            probe::check_command(&path.join(command), command, &manifest.version)?;
        }
        if manifest.camera_program.is_some() {
            let program = path.join(CAMERA_PROGRAM);
            probe::check_camera_program(&program, &manifest.version, &manifest.commit)?;
        }
        Ok(manifest)
    }

    /// Brings the commands in line with the version that is active now, and
    /// removes what is no longer needed.
    fn finish(
        &self,
        active: &str,
        manifest: &Manifest,
        before: Option<&crate::versions::Generation>,
    ) -> Result<Change, Error> {
        let names = manifest.commands().collect();
        self.commands
            .replace_python(manifest.commands())
            .and_then(|()| self.commands.remove_except(&names))
            .map_err(|error| {
                error.after(format!(
                    "{active} is active, but not all commands use it yet"
                ))
            })?;
        // The change is complete, so nothing below makes it fail.
        let mut notes: Vec<_> = match self.versions.prune(before) {
            Ok(left) => left
                .iter()
                .map(|path| {
                    format!(
                        "{} contains other files, so it was not removed",
                        path.display()
                    )
                })
                .collect(),
            Err(error) => vec![format!("old versions were not removed: {error}")],
        };
        notes.extend(names.iter().find_map(|name| self.commands.hidden(name)));
        self.change(notes)
    }

    fn change(&self, mut notes: Vec<String>) -> Result<Change, Error> {
        let current = self.versions.current()?;
        for Running { process, version } in self.versions.running().unwrap_or_default() {
            if current
                .as_ref()
                .is_none_or(|current| current.active != version)
            {
                notes.push(format!(
                    "process {process} still runs {version} and keeps it until it ends"
                ));
            }
        }
        let (active, previous) = current.map_or((None, None), |current| {
            (Some(current.active), current.previous)
        });
        Ok(Change {
            active,
            previous,
            notes,
        })
    }

    /// Keeps other processes from changing the installation. The system releases
    /// the lock when this process ends, however that happens.
    fn lock(&self) -> Result<Lock, Error> {
        let path = self.versions.root.join(LOCK);
        let failed = |source| Error::disk("lock", &path, source);
        loop {
            let opened = File::options()
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path);
            let file = match opened {
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    return Err(Error::NotInstalled);
                }
                opened => opened.map_err(failed)?,
            };
            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    return Err(Error::Busy(self.versions.root.clone()));
                }
                Err(TryLockError::Error(error)) => return Err(failed(error)),
            }
            // Another process may have removed the installation and with it the
            // file, before it was locked here.
            let own = file.metadata().map_err(failed)?;
            match path.metadata() {
                Ok(found) if (found.dev(), found.ino()) == (own.dev(), own.ino()) => {
                    return Ok(Lock(file));
                }
                _ => {}
            }
        }
    }
}

const LOCK: &str = "lock";

struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        // Closing alone is not enough while a process that another thread is
        // starting right now still has a copy of the handle.
        let _ = self.0.unlock();
    }
}
