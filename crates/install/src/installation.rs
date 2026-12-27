use std::{
    collections::BTreeSet,
    env,
    fs::{File, TryLockError},
    io::ErrorKind,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use rustix::fs::{Access, access};

use crate::{
    Error, Owner, Running,
    commands::{Commands, is_same},
    disk::{CopyError, Disk, HeldLock},
    error::quoted,
    manifest::{CAMERA_PROGRAM, FileRecord, Manifest},
    ownership::{self, exists, is_directory},
    probe,
    release::Release,
    running,
    settings::Settings,
    versions::{Removal, Versions, is_unfinished_version, read_manifest},
};

/// The directory below that of the data of all programs. It is not called
/// `cam-recorder`, because the environment of another program with that name can
/// be there.
pub(crate) const DIRECTORY: &str = "cam-recorder-install";
pub(crate) const LOCK: &str = "lock";
const SETTINGS: &str = "settings.json";
const RECORDER: &str = "cam-recorder";

/// The programs that one user has installed.
#[derive(Clone)]
pub struct Installation {
    root: PathBuf,
    default_commands: PathBuf,
    disk: Disk,
}

/// What an installation needs to know besides the release.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Where the first installation creates the commands, instead of
    /// `~/.local/bin`. An update keeps the directory.
    pub commands: Option<PathBuf>,
    /// The camera program that was built on this computer.
    pub camera_program: Option<PathBuf>,
    /// Allows an update to lose the ability to use cameras.
    pub without_camera_program: bool,
}

/// The state after a change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub active: Option<String>,
    /// What the operator should know about it, one sentence each.
    pub notes: Vec<String>,
}

/// The state of an installation.
#[derive(Debug)]
pub struct Status {
    pub active: Option<Version>,
    /// The commands of the active version and whom their names belong to.
    pub commands: Vec<(PathBuf, Owner)>,
    pub running: Vec<Running>,
    /// The versions that a program uses whose process Linux hides. Does not have
    /// the version that this program holds with [`crate::keep_version_in_use`].
    pub hidden: Vec<String>,
    pub others: Vec<OtherVersion>,
    /// Why nothing is known about the commands.
    pub problem: Option<Error>,
}

/// A version that is not active, but still on the disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OtherVersion {
    pub directory: PathBuf,
    /// Whether everything in it proves that it is from this installer.
    pub is_removable: bool,
    /// Whether a program runs it.
    pub is_used: bool,
    /// Whether its files can be deleted.
    pub is_writable: bool,
}

impl OtherVersion {
    /// When it goes, or what the operator can do.
    pub fn next_step(&self) -> String {
        match (self.is_removable, self.is_used) {
            (false, false) => {
                "It was changed by somebody else. Delete it if you do not need it".to_owned()
            }
            (false, true) => "It was changed by somebody else. Delete it when the program that \
                              runs it has ended, if you do not need it"
                .to_owned(),
            (true, _) if !self.is_writable => make_writable(&self.directory),
            (true, false) => "The next installation tries to remove it".to_owned(),
            (true, true) => "The first installation after the program that runs it has ended \
                             tries to remove it"
                .to_owned(),
        }
    }
}

fn is_writable(directory: &Path) -> bool {
    access(directory, Access::WRITE_OK | Access::EXEC_OK).is_ok()
}

fn make_writable(directory: &Path) -> String {
    format!(
        "Nothing in it can be deleted. Run `chmod u+w {}`, then the next attempt can remove it",
        quoted(directory)
    )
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
        Ok(Self::at(&data, &home.join(".local/bin")))
    }

    /// An installation that keeps its files in a directory of its own in `data`
    /// and creates its commands in `commands`, unless it was told otherwise. Both
    /// paths are absolute.
    pub fn at(data: &Path, commands: &Path) -> Self {
        Self::with_disk(data, commands, Disk::default())
    }

    pub(crate) fn with_disk(data: &Path, commands: &Path, disk: Disk) -> Self {
        Self {
            root: data.join(DIRECTORY),
            default_commands: commands.to_owned(),
            disk,
        }
    }

    fn versions(&self) -> Versions<'_> {
        Versions {
            root: self.root.clone(),
            disk: &self.disk,
        }
    }

    fn commands(&self, settings: &Settings) -> Commands<'_> {
        let mut commands = Commands {
            directory: settings.commands.clone(),
            current: self.versions().current_link(),
            disk: &self.disk,
            is_used: false,
        };
        // Whoever cannot read the directory cannot use commands in it either.
        commands.is_used = commands.own().is_ok_and(|own| !own.is_empty());
        commands
    }

    fn settings(&self) -> Result<Settings, Error> {
        let path = self.root.join(SETTINGS);
        let versions = self.versions();
        match Settings::read(&path)? {
            Some(saved) => Ok(saved),
            // They are written before a version is complete, so they were lost, and
            // its commands can be in any directory.
            None if exists(&versions.current_link()) || !versions.complete()?.is_empty() => {
                Err(Error::UnknownCommandDirectory(path))
            }
            None => Ok(Settings::new(self.default_commands.clone())),
        }
    }

    /// The settings, if commands can be created in their directory.
    fn usable_settings(&self) -> Result<Settings, Error> {
        let settings = self.settings()?;
        let is_usable = if self.commands(&settings).own().is_err() {
            // Before the first installation, the usual error says more.
            !exists(&self.root.join(SETTINGS))
        } else {
            let versions = self.versions();
            // Another one than the usual one can be on a disk that is not mounted.
            // It is created before a version is complete.
            settings.commands.is_dir()
                || settings.commands == self.default_commands
                || !exists(&versions.current_link()) && versions.complete()?.is_empty()
        };
        if is_usable {
            Ok(settings)
        } else {
            Err(Error::MissingCommandDirectory(settings.commands))
        }
    }

    /// The settings with the directory that was asked for.
    fn chosen_settings(&self, options: &Options) -> Result<Settings, Error> {
        let Some(directory) = &options.commands else {
            return self.usable_settings();
        };
        let directory = std::path::absolute(directory)
            .map_err(|error| Error::disk("find", directory, error))?;
        match Settings::read(&self.root.join(SETTINGS))? {
            Some(saved) if is_same(&saved.commands, &directory) => Ok(saved),
            Some(saved) if self.commands(&saved).is_used => {
                Err(Error::OtherCommandDirectory(saved.commands))
            }
            _ => Ok(Settings::new(directory)),
        }
    }

    /// Installs a release, which is an archive or a directory, and makes it the
    /// active version. The one that was active is removed.
    ///
    /// Programs that are running keep their version until they end.
    pub fn install(&self, release: &Path, options: &Options) -> Result<Change, Error> {
        // What cannot be used is refused before anything is changed.
        let release = Release::open(release)?;
        self.disk.create_directories(&self.root)?;
        let _lock = self.lock()?;
        let result = self
            .check()
            .and_then(|before| self.change_version(&release, options, before.as_deref()));
        if !matches!(result, Ok(_) | Err(Error::Incomplete { .. })) && self.is_unused() {
            // What stays is no reason to hide the first error.
            let _ = self.remove_storage();
        }
        result
    }

    /// Installs a release. If that fails, everything that was there before is as it
    /// was, except for what an interrupted installation left.
    fn change_version(
        &self,
        release: &Release<'_>,
        options: &Options,
        before: Option<&str>,
    ) -> Result<Change, Error> {
        let versions = self.versions();
        let existing = versions.names()?;
        let path = self.root.join(SETTINGS);
        let saved = Settings::read(&path)?;
        let was_installed = before.is_some() || !versions.complete()?.is_empty();
        let result = self.install_from(release, options, before);
        // After an incomplete change, a power failure could return to the version
        // before.
        if !matches!(result, Ok(_) | Err(Error::Incomplete { .. })) {
            // Nothing that fails here is as important as the first error.
            let _ = versions.prune_except(|name| {
                !is_unfinished_version(name) && existing.contains(&name.into())
            });
            let _ = match saved {
                // A new version that a program holds stays, and needs them. So do
                // new commands that could not be removed.
                None if !was_installed
                    && (!versions.complete().is_ok_and(|names| names.is_empty())
                        || self.knows_commands()) =>
                {
                    Ok(())
                }
                None => Settings::remove(&self.disk, &path),
                Some(saved) if Settings::read(&path).ok().flatten().as_ref() != Some(&saved) => {
                    saved.write(&self.disk, &path)
                }
                Some(_) => Ok(()),
            };
        }
        result
    }

    /// Whether the settings lead to commands of this installation.
    fn knows_commands(&self) -> bool {
        Settings::read(&self.root.join(SETTINGS))
            .is_ok_and(|saved| saved.is_some_and(|saved| self.commands(&saved).is_used))
    }

    /// Whether nothing here says that there is an installation.
    fn is_unused(&self) -> bool {
        let versions = self.versions();
        !matches!(Settings::read(&self.root.join(SETTINGS)), Ok(Some(_)))
            && !versions.names().is_ok_and(|names| !names.is_empty())
            && !matches!(versions.current(), Ok(Some(_)))
    }

    fn install_from(
        &self,
        release: &Release<'_>,
        options: &Options,
        before: Option<&str>,
    ) -> Result<Change, Error> {
        let versions = self.versions();
        let settings = self.chosen_settings(options)?;
        let commands = self.commands(&settings);
        let mut manifest = release.manifest().clone();
        if let Some(program) = &options.camera_program {
            add_camera_program(program, &mut manifest)?;
        }
        let mut notes = Vec::new();
        // Without the link, any of the complete versions can have been active.
        let old = before.map_or_else(|| versions.complete(), |name| Ok(vec![name.to_owned()]))?;
        for name in &old {
            notes.extend(self.check_nothing_is_lost(name, &manifest, options)?);
        }
        commands.check(manifest.commands())?;
        let path = self.root.join(SETTINGS);
        let saved = Settings::read(&path)?;
        // Then they can be in another one, which nobody remembers.
        let searched = saved.as_ref().unwrap_or(&settings);
        if !old.is_empty() && !self.commands(searched).is_used {
            notes.push(self.no_commands_in(searched));
        }
        // What an interrupted installation left could fill the disk. Whatever stays
        // is looked at again at the end, and is no reason to refuse a release.
        let _ = versions.prune_except(|name| !is_unfinished_version(name));
        let _ = Settings::remove_unfinished(&self.disk, &path);
        let staged = versions.stage(&manifest)?;
        release.copy(&self.disk, &staged)?;
        for name in manifest.commands() {
            probe::check_command(&staged.join(name), name, &manifest.version)?;
        }
        if let Some(program) = &options.camera_program
            && let Some(record) = manifest.files.get(CAMERA_PROGRAM)
        {
            self.copy_camera_program(program, record, &staged)?;
        }
        // Both before a version is complete, so that one without them shows that they
        // were lost.
        self.disk.create_directories(&settings.commands)?;
        if saved.as_ref() != Some(&settings) {
            settings.write(&self.disk, &path)?;
        }
        let name = versions.add(&staged)?;
        if let Some(program) = &options.camera_program {
            check_copy(program, &versions.path(&name), &manifest)?;
        }
        let created = commands.create_missing(manifest.commands())?;
        let is_new = before != Some(&*name);
        if is_new {
            versions.activate(&name).map_err(|error| match error {
                Error::Incomplete { .. } => error,
                error => commands.take_back(&created, error),
            })?;
        }
        if !is_new {
            notes.push("this version was already active".to_owned());
        }
        if manifest.commands().any(|name| name == RECORDER) && manifest.camera_program.is_none() {
            notes.push(
                "it has no camera program, so it can inspect recordings but not use cameras"
                    .to_owned(),
            );
        }
        let names: BTreeSet<_> = manifest.commands().collect();
        commands.remove_except(&names).map_err(|error| {
            error.after(format!(
                "{name} is active, but commands that it does not have were not removed"
            ))
        })?;
        // The change is complete, so nothing below makes it fail.
        match versions.prune() {
            Ok(left) => notes.extend(left.iter().map(|(name, why)| self.still_there(name, why))),
            Err(error) => notes.push(format!("old versions were not removed: {error}")),
        }
        notes.extend(names.iter().find_map(|name| commands.hidden(name)));
        Ok(Change {
            active: Some(name),
            notes,
        })
    }

    fn copy_camera_program(
        &self,
        program: &Path,
        record: &FileRecord,
        staged: &Path,
    ) -> Result<(), Error> {
        let copy = staged.join(CAMERA_PROGRAM);
        let refuse = |problem: String| Error::OtherCameraProgram {
            path: program.to_owned(),
            problem,
        };
        File::open(program)
            .map_err(CopyError::Source)
            .and_then(|source| self.disk.write_new(&copy, source, record, true))
            .map_err(|error| match error {
                CopyError::Source(error) => refuse(format!("it cannot be read: {error}")),
                CopyError::Disk(error) => error,
                CopyError::Changed => refuse("it changed while it was copied".to_owned()),
            })
    }

    /// Refuses an update after which a program would be missing. Returns a note if
    /// that cannot be known.
    fn check_nothing_is_lost(
        &self,
        active: &str,
        new: &Manifest,
        options: &Options,
    ) -> Result<Option<String>, Error> {
        // An update also repairs damaged files. The manifest still says which
        // programs there were.
        let old = match read_manifest(&self.versions().path(active)) {
            Ok(old) => old,
            Err(error) => {
                let mut note = format!(
                    "whether the new version lacks something could not be checked: {error}"
                );
                if new.camera_program.is_none() && !options.without_camera_program {
                    note.push_str(
                        ". If this computer has cameras, install the release again with \
                         --camera-program",
                    );
                }
                return Ok(Some(note));
            }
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
        Ok(None)
    }

    /// Removes all versions and commands. Files that no installer created stay.
    pub fn uninstall(&self) -> Result<Change, Error> {
        let _lock = self.lock()?;
        let active = self.check()?;
        let versions = self.versions();
        // Fails here if it is not known where the commands are, before anything is
        // changed.
        let settings = self.settings()?;
        versions.check_nothing_runs()?;
        let was_installed = active.is_some() || !versions.complete()?.is_empty();
        let commands = self.commands(&settings);
        let partly = |error: Error| error.after("only a part of the installation is removed");
        // A directory that cannot be read is named below.
        if commands.own().is_ok() {
            commands.remove_except(&BTreeSet::new()).map_err(partly)?;
        }
        // Looks again for programs, because one can have been started since.
        let left = versions.remove_all().map_err(partly)?;
        let mut notes: Vec<_> = left
            .iter()
            .map(|(name, why)| self.still_there(name, why))
            .collect();
        let is_failed = |(_, why): &(String, Removal)| matches!(why, Removal::Failed(_));
        if left.iter().any(is_failed) {
            return Err(partly(Error::NotRemoved(notes)));
        }
        if was_installed && !commands.is_used {
            notes.push(self.no_commands_in(&settings));
        }
        let is_used = |(_, why): &(String, Removal)| matches!(why, Removal::InUse(_));
        if left.iter().any(is_used) {
            notes.push("uninstall again when the programs have ended".to_owned());
        } else if self.remove_storage().map_err(partly)? && left.is_empty() {
            notes.push(format!(
                "{} contains other files, so it is still there",
                self.root.display()
            ));
        }
        Ok(Change {
            active: None,
            notes,
        })
    }

    /// Removes the files around the versions. Returns whether something of
    /// somebody else is still there.
    fn remove_storage(&self) -> Result<bool, Error> {
        let versions = self.versions().directory();
        if is_directory(&versions) {
            // Otherwise a power failure could bring a version back, but not the
            // settings.
            self.disk.sync_directory(&versions)?;
            self.disk.remove_empty(&versions)?;
            self.disk.sync_directory(&self.root)?;
        }
        Settings::remove(&self.disk, &self.root.join(SETTINGS))?;
        // Whoever waits for this file notices that it is gone, see `lock`.
        self.disk
            .remove(&self.root.join(LOCK), ownership::is_empty_file)?;
        if self.root.is_symlink() {
            // A person created the link and the directory behind it.
            return Ok(false);
        }
        Ok(!self.disk.remove_empty(&self.root)?)
    }

    fn still_there(&self, name: &str, why: &Removal) -> String {
        match why {
            Removal::InUse(processes) => format!(
                "{} still runs {name}. The first installation after it has ended tries to remove \
                 that version",
                who(processes)
            ),
            Removal::LeftInUse(processes) => format!(
                "{} still runs {name}, which was changed by somebody else. Delete {} when it has \
                 ended, if you do not need it",
                who(processes),
                self.versions().path(name).display()
            ),
            Removal::Failed(problem) => {
                let directory = self.versions().path(name);
                let next = if is_writable(&directory) {
                    String::new()
                } else {
                    format!(". {}", make_writable(&directory))
                };
                format!("{name} was not removed: {problem}{next}")
            }
            Removal::Left(names) if !names.is_empty() => format!(
                "{} is still there, because it contains {} from somebody else. Delete it if you \
                 do not need it",
                self.versions().path(name).display(),
                some_of(names)
            ),
            Removal::Left(_) | Removal::Done => format!(
                "{} was changed by somebody else, so it is still there. Delete it if you do not \
                 need it",
                self.versions().path(name).display()
            ),
        }
    }

    /// The commands are nowhere else remembered, so a person has to look.
    fn no_commands_in(&self, settings: &Settings) -> String {
        let directory = settings.commands.display();
        match self.commands(settings).own() {
            Err(error) => format!(
                "{directory} cannot be read: {error}. If commands of this installation are in \
                 there, delete them"
            ),
            Ok(_) => format!(
                "{directory} had no command of this installation. If there are some in another \
                 directory, delete them there"
            ),
        }
    }

    /// The directory with everything but the commands.
    pub fn directory(&self) -> &Path {
        &self.root
    }

    pub fn status(&self) -> Result<Status, Error> {
        let versions = self.versions();
        let current = versions.current()?;
        let mut commands = Vec::new();
        let mut problem = None;
        if let Some(name) = &current
            // Also if other files of the version are damaged.
            && let Ok(manifest) = read_manifest(&versions.path(name))
        {
            match self.usable_settings() {
                Ok(settings) => {
                    let own = self.commands(&settings);
                    for name in manifest.commands() {
                        commands.push((own.path(name), own.owner(name.as_ref())?));
                    }
                }
                Err(error) => problem = Some(error),
            }
        }
        let names = versions.names()?.into_iter();
        let others = names.filter(|name| current.as_ref() != Some(name));
        let running = versions.running()?;
        let hidden = versions.hidden(&running)?;
        Ok(Status {
            others: others
                .map(|name| OtherVersion {
                    is_removable: versions.is_own(&name),
                    is_used: running.iter().any(|running| running.version == name)
                        || hidden.contains(&name),
                    is_writable: is_writable(&versions.path(&name)),
                    directory: versions.path(&name),
                })
                .collect(),
            hidden,
            active: current.map(|name| Version {
                manifest: versions.verify(&name),
                name,
            }),
            commands,
            running,
            problem,
        })
    }

    /// Refuses something of somebody else in the places that a change needs, so
    /// that it stops before it begins. Returns the active version.
    fn check(&self) -> Result<Option<String>, Error> {
        Settings::check(&self.root.join(SETTINGS))?;
        self.versions().check()
    }

    /// Keeps other processes from changing the installation. The system releases
    /// the lock when this process ends, however that happens. Before that, nothing
    /// here can be judged, because another process may be changing it.
    fn lock(&self) -> Result<HeldLock, Error> {
        if !self.root.is_dir() {
            return Err(Error::NotInstalled(self.root.clone()));
        }
        running::release_version();
        let path = self.root.join(LOCK);
        let failed = |source| Error::disk("lock", &path, source);
        loop {
            let file = self.disk.open_lock(&path)?;
            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => return Err(Error::Busy(self.root.clone())),
                Err(TryLockError::Error(error)) => return Err(failed(error)),
            }
            let lock = HeldLock(file);
            // Another process may have removed the installation and with it the
            // file, before it was locked here.
            let own = lock.0.metadata().map_err(failed)?;
            match path.metadata() {
                Ok(found) if (found.dev(), found.ino()) == (own.dev(), own.ino()) => {
                    return Ok(lock);
                }
                Err(error) if error.kind() != ErrorKind::NotFound => return Err(failed(error)),
                _ => {}
            }
        }
    }
}

/// The names, or the first of them if they are many.
fn some_of(names: &[String]) -> String {
    match names {
        [first, second, third, rest @ ..] if !rest.is_empty() => {
            format!("{first}, {second}, {third} and {} more", rest.len())
        }
        names => names.join(", "),
    }
}

fn who(processes: &[u32]) -> String {
    let processes: Vec<_> = processes.iter().map(u32::to_string).collect();
    match processes.as_slice() {
        [] => "a program".to_owned(),
        processes => format!("process {}", processes.join(" and ")),
    }
}

/// Asks the camera program what it is, and describes it in the manifest.
fn add_camera_program(program: &Path, manifest: &mut Manifest) -> Result<(), Error> {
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
    let record = FileRecord::of(program).map_err(unreadable)?;
    let program = std::path::absolute(program).map_err(unreadable)?;
    let built = probe::check_camera_program(&program, &manifest.version, &manifest.commit)?;
    manifest.camera_program = Some(built);
    manifest.files.insert(CAMERA_PROGRAM.to_owned(), record);
    Ok(())
}

/// Asks the installed copy of a camera program as well, because a program can
/// need files that are beside the original.
fn check_copy(program: &Path, directory: &Path, manifest: &Manifest) -> Result<(), Error> {
    let copy = directory.join(CAMERA_PROGRAM);
    let problem = match probe::check_camera_program(&copy, &manifest.version, &manifest.commit) {
        Ok(built) if manifest.camera_program.as_ref() == Some(&built) => return Ok(()),
        Ok(built) => format!("it says SDK {}", built.sdk),
        Err(Error::Program { problem, .. } | Error::OtherCameraProgram { problem, .. }) => problem,
        Err(error) => return Err(error),
    };
    Err(Error::OtherCameraProgram {
        path: program.to_owned(),
        problem: format!(
            "it works there, but not from {}: {problem}",
            directory.display()
        ),
    })
}
