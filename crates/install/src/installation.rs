mod decision;
mod plan;

use std::{
    collections::BTreeSet,
    fs::{File, TryLockError},
    io::ErrorKind,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};

use rustix::fs::{Access, access};

use self::decision::{Decision, Wanted, older_note};

use crate::{
    BlockState, Channel, Error, Owner, Running, Sdk, Shell, ShellSetup, camera,
    commands::{Commands, is_same},
    computer::{self, Computer},
    disk::{CopyError, Disk, HeldLock, PROGRAM},
    error::quoted,
    github::{Build, GitHub},
    manifest::{CAMERA_PROGRAM, FileRecord, Manifest},
    ownership::{self, exists, is_directory},
    probe,
    release::Release,
    running,
    settings::Settings,
    shell::{self, Block},
    versions::{Removal, Versions, is_unfinished_version, parts_of_name, read_manifest},
    work::{self, Work},
};

/// The directory below that of the data of all programs. It is not called
/// `cam-recorder`, because the environment of another program with that name can
/// be there.
pub(crate) const DIRECTORY: &str = "cam-recorder-install";
pub(crate) const LOCK: &str = "lock";
const SETTINGS: &str = "settings.json";
const RECORDER: &str = "cam-recorder";
/// For one question to GitHub, when nobody or somebody waits for more than that.
const PATIENCE: Duration = Duration::from_secs(30);
const SHORT_PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });

/// The programs that one user has installed.
#[derive(Clone)]
pub struct Installation {
    root: PathBuf,
    default_commands: PathBuf,
    disk: Disk,
    computer: Computer,
}

/// Where a release comes from.
#[derive(Clone, Debug)]
pub enum Source {
    /// An archive or a directory on this computer.
    File(PathBuf),
    /// The same, but it is the newest build of the channel, which was loaded before.
    Loaded(PathBuf),
    /// The channel of the installation, with a version if it should not be the
    /// newest one.
    Channel(Option<String>),
}

/// Whether this computer records with cameras. Then every version needs a camera
/// program.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Cameras {
    /// As it was. A new installation has no cameras.
    #[default]
    Keep,
    No,
    /// Every version gets a camera program that is built here.
    Build,
    /// This version gets a camera program that exists already.
    Ready(PathBuf),
}

/// What an installation needs to know besides the release.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Where the first installation creates the commands, instead of
    /// `~/.local/bin`. An update keeps the directory.
    pub commands: Option<PathBuf>,
    /// Where updates come from, instead of where they came from before.
    pub channel: Option<Channel>,
    pub cameras: Cameras,
    pub shells: Vec<ShellSetup>,
}

/// What an update would do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Update {
    /// There is nothing newer, for the reason that is given.
    None(String),
    /// The build with this name would be installed.
    Available(String),
    /// There is nothing newer, but the build with this name would be installed again.
    Again { build: String, problem: String },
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
    /// Why nothing is known about commands, channel, cameras and shells.
    pub problem: Option<Error>,
    pub channel: Option<Channel>,
    pub cameras: bool,
    pub sdk: Option<Sdk>,
    pub shells: Vec<(Shell, PathBuf, Result<BlockState, Error>)>,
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
    /// An error if a file is missing or was changed, or if the programs do not
    /// belong together.
    pub manifest: Result<Manifest, Error>,
    /// Whether the programs were asked what they were built from. They are not while
    /// one of them runs, because that could disturb a recording.
    pub is_asked: bool,
}

impl Installation {
    /// The installation in the home directory of this user.
    pub fn of_this_user() -> Result<Self, Error> {
        let computer = Computer::this()?;
        let home = &computer.home;
        let data = computer::absolute("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share"));
        let commands = home.join(".local/bin");
        let installation = Self::new(&data, &commands, computer, Disk::default());
        let program = running::this_program()?;
        if let Some(own) = program.parent().and_then(running::installation_root)
            && !is_same(own, installation.directory())
        {
            return Err(Error::Choice(format!(
                "this program belongs to {}, but HOME and XDG_DATA_HOME select {}. Restore the \
                 environment of the installation or run its own program",
                own.display(),
                installation.directory().display()
            )));
        }
        Ok(installation)
    }

    /// An installation that keeps its files in a directory of its own in `data`
    /// and creates its commands in `commands`, unless it was told otherwise. Both
    /// paths are absolute.
    pub(crate) fn new(data: &Path, commands: &Path, computer: Computer, disk: Disk) -> Self {
        Self {
            root: data.join(DIRECTORY),
            default_commands: commands.to_owned(),
            disk,
            computer,
        }
    }

    fn github(&self, limit: Duration) -> GitHub<'_> {
        GitHub {
            computer: &self.computer,
            limit,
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

    fn saved(&self) -> Result<Option<Settings>, Error> {
        Settings::read(&self.root.join(SETTINGS))
    }

    fn settings(&self) -> Result<Settings, Error> {
        let path = self.root.join(SETTINGS);
        let versions = self.versions();
        match self.saved()? {
            Some(saved) => Ok(saved),
            // They are written before a version is complete, so they were lost, and
            // its commands can be in any directory.
            None if exists(&versions.current_link()) || !versions.complete()?.is_empty() => {
                Err(Error::UnknownCommandDirectory(path))
            }
            None => Ok(Settings::new(self.default_commands.clone())),
        }
    }

    /// The settings with everything that was asked for, except the shells.
    fn chosen_settings(&self, options: &Options) -> Result<Settings, Error> {
        let mut settings = if let Some(directory) = &options.commands {
            let directory = std::path::absolute(directory)
                .map_err(|error| Error::disk("find", directory, error))?;
            match self.saved()? {
                Some(saved) if is_same(&saved.commands, &directory) => saved,
                Some(saved) if self.commands(&saved).is_used => {
                    return Err(Error::OtherCommandDirectory(saved.commands));
                }
                Some(mut saved) => {
                    saved.commands = directory;
                    saved
                }
                None => {
                    let mut settings = Settings::new(directory);
                    settings.cameras = self.has_camera_program()?;
                    settings
                }
            }
        } else {
            self.usable_settings()?
        };
        settings.channel = options.channel.or(settings.channel);
        settings.cameras = match options.cameras {
            Cameras::Keep => settings.cameras,
            Cameras::No => false,
            Cameras::Build | Cameras::Ready(_) => true,
        };
        Ok(settings)
    }

    /// The settings, if commands can be created in their directory.
    fn usable_settings(&self) -> Result<Settings, Error> {
        let settings = self.settings()?;
        // A saved custom directory already existed, even if the first switch failed.
        // Recreating it could write to the mount point of an absent disk.
        let commands = self.commands(&settings).own();
        let directory = &settings.commands;
        if commands.is_ok()
            && (directory.is_dir() || *directory == self.default_commands && !exists(directory))
        {
            return Ok(settings);
        }
        if !exists(&self.root.join(SETTINGS)) {
            commands?;
            // A dangling link looks like an empty directory to Commands::own.
            directory
                .metadata()
                .map_err(|error| Error::disk("read", directory, error))?;
        }
        Err(Error::MissingCommandDirectory(settings.commands))
    }

    /// The version to repair. The link to it can be missing, but not be guessed.
    fn version_to_repair(&self, active: Option<String>) -> Result<String, Error> {
        let mut installed = self.installed(active.as_deref())?;
        match (installed.pop(), installed.is_empty()) {
            (Some(name), true) => Ok(name),
            (None, _) => Err(self.not_installed()),
            (Some(_), false) => Err(ambiguous_version()),
        }
    }

    /// The version that is active. Without the link to it, any of the complete ones
    /// can have been that.
    fn installed(&self, active: Option<&str>) -> Result<Vec<String>, Error> {
        match active {
            Some(name) => Ok(vec![name.to_owned()]),
            None => self.versions().complete(),
        }
    }

    /// Whether an installed version could use cameras, as far as its files tell.
    fn has_camera_program(&self) -> Result<bool, Error> {
        let versions = self.versions();
        let installed = self.installed(versions.current()?.as_deref())?;
        Ok(installed
            .iter()
            .any(|name| exists(&versions.path(name).join(CAMERA_PROGRAM))))
    }

    /// Whether nothing is installed yet.
    pub fn is_empty(&self) -> Result<bool, Error> {
        Ok(self
            .installed(self.versions().current()?.as_deref())?
            .is_empty())
    }

    /// The shells of this computer that are not set up yet.
    pub fn new_shells(&self) -> Result<Vec<Shell>, Error> {
        let blocks = self.saved()?.map_or_else(Vec::new, |saved| saved.shells);
        let is_new = |shell: &Shell| {
            shell::is_used(*shell, &self.computer)
                && !blocks.iter().any(|block| block.shell == *shell)
        };
        Ok(Shell::ALL.into_iter().filter(is_new).collect())
    }

    pub fn startup_file(&self, shell: Shell) -> PathBuf {
        shell::file(shell, &self.computer)
    }

    /// Where the commands are or would be created, and whether a shell looks
    /// there.
    pub fn command_directory(&self, options: &Options) -> Result<(PathBuf, bool), Error> {
        let directory = self.chosen_settings(options)?.commands;
        let is_found = self.computer.finds_commands_in(&directory);
        Ok((directory, is_found))
    }

    /// Whether the release has the recorder, which can use cameras.
    pub fn has_recorder(release: &Path) -> Result<bool, Error> {
        Ok(check_recorder(Release::open(release)?.manifest()).is_ok())
    }

    /// Refuses a release that is not the one that was asked for.
    pub fn check_version(release: &Path, wanted: &str) -> Result<(), Error> {
        let release = Release::open(release)?;
        let found = &release.manifest().version;
        if found == number(wanted) {
            Ok(())
        } else {
            Err(Error::Choice(format!(
                "the files are version {found} and not {wanted}, which was asked for"
            )))
        }
    }

    /// Refuses a main build from another workflow run.
    pub fn check_commit(release: &Path, wanted: &str) -> Result<(), Error> {
        let release = Release::open(release)?;
        let found = &release.manifest().commit;
        if found == wanted {
            Ok(())
        } else {
            Err(Error::Choice(format!(
                "the files are from commit {found} instead of {wanted}"
            )))
        }
    }

    /// The channel for install.sh when no version or channel was requested.
    pub fn saved_channel(&self) -> Result<Channel, Error> {
        Ok(self
            .saved()?
            .and_then(|settings| settings.channel)
            .unwrap_or(Channel::Stable))
    }

    pub fn sdk(&self) -> Option<Sdk> {
        Sdk::find(&self.computer)
    }

    /// Installs a release from an archive or a directory and makes it the active
    /// version. The one that was active is removed.
    ///
    /// Programs that are running keep their version until they end.
    pub fn install(&self, release: &Path, options: &Options) -> Result<Change, Error> {
        // What cannot be used is refused before anything is changed.
        let release = Release::open(release)?;
        self.change_first(|before| {
            let installed = self.installed(before)?;
            let mut change = self.install_from(&release, options, before)?;
            change.notes.extend(
                installed
                    .iter()
                    .filter_map(|name| older_note(release.manifest(), name)),
            );
            Ok(change)
        })
    }

    /// The same with the newest build of a channel that was loaded before, unless the
    /// installed one is newer.
    pub fn install_loaded(&self, release: &Path, options: &Options) -> Result<Change, Error> {
        self.change_first(|before| self.install_found(Wanted::Loaded(release), options, before))
    }

    /// Where the first version comes from, or `None` if that is known.
    pub fn first_channel(&self) -> Result<Option<Channel>, Error> {
        let is_known = self.saved()?.is_some_and(|saved| saved.channel.is_some());
        Ok((!is_known && self.is_empty()?).then_some(Channel::Stable))
    }

    /// The same with the newest build of a channel, or the release with a version.
    pub fn install_from_channel(
        &self,
        version: Option<String>,
        options: &Options,
    ) -> Result<Change, Error> {
        self.change_first(|before| self.install_found(Wanted::new(&version), options, before))
    }

    /// Installs a newer version from the channel of the installation, or the
    /// version that is named.
    pub fn update(&self, version: Option<String>, options: &Options) -> Result<Change, Error> {
        let (_lock, before) = self.begin()?;
        if self.installed(before.as_deref())?.is_empty() {
            return Err(self.not_installed());
        }
        self.change_version(before.as_deref(), |before| {
            self.install_found(Wanted::new(&version), options, before)
        })
    }

    /// Changes an installation that may not exist yet.
    fn change_first(
        &self,
        install: impl FnOnce(Option<&str>) -> Result<Change, Error>,
    ) -> Result<Change, Error> {
        self.disk.create_directories(&self.root)?;
        let _lock = self.lock()?;
        let result = self
            .check_and_clean()
            .and_then(|before| self.change_version(before.as_deref(), install));
        if !matches!(result, Ok(_) | Err(Error::Incomplete { .. })) && self.is_unused() {
            // What stays is no reason to hide the first error.
            let _ = self.remove_storage();
        }
        result
    }

    /// Runs a change of the active version. If that fails, everything that was there
    /// before is as it was, except for what an interrupted installation left.
    fn change_version(
        &self,
        before: Option<&str>,
        install: impl FnOnce(Option<&str>) -> Result<Change, Error>,
    ) -> Result<Change, Error> {
        let versions = self.versions();
        let existing = versions.names()?;
        let path = self.root.join(SETTINGS);
        let mut saved = self.saved()?;
        let was_installed = !self.installed(before)?.is_empty();
        let result = install(before);
        // After an incomplete change, a power failure could return to the version
        // before.
        if !matches!(result, Ok(_) | Err(Error::Incomplete { .. })) {
            // Nothing that fails here is as important as the first error.
            let _ = versions.prune_except(|name| {
                !is_unfinished_version(name) && existing.contains(&name.into())
            });
            let left_commands =
                matches!(&result, Err(Error::NotTakenBack { left, .. }) if !left.is_empty());
            if left_commands
                && let Some(saved) = &mut saved
                && let Ok(Some(now)) = self.saved()
            {
                // Keep the address of the remaining links, but restore channel and cameras.
                saved.commands = now.commands;
                saved.previous_commands = now.previous_commands;
            }
            let _ = match saved {
                // A new version that a program holds stays, and needs them. So do
                // new commands that could not be removed.
                None if !was_installed
                    && (left_commands
                        || !versions.complete().is_ok_and(|names| names.is_empty())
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

    /// What to say if the commands of an earlier installation are not where they are
    /// expected. Then they can be in another directory, which nobody remembers.
    fn other_directory(&self, saved: Option<&Settings>, settings: &Settings) -> Option<String> {
        if let Some(note) = previous_commands(settings) {
            return Some(note);
        }
        let is_installed = self
            .versions()
            .current()
            .and_then(|active| self.installed(active.as_deref()))
            .is_ok_and(|installed| !installed.is_empty());
        let expected = saved.unwrap_or(settings);
        ((is_installed || saved.is_some()) && !self.commands(expected).is_used)
            .then(|| self.no_commands_in(expected))
    }

    /// Remember the old directory until the operator can be told that its commands
    /// are missing. Never use this path to delete anything.
    fn save_commands(
        &self,
        saved: Option<&Settings>,
        settings: &mut Settings,
    ) -> Result<(), Error> {
        if let Some(saved) = saved
            && settings.previous_commands.is_none()
            && !self.commands(saved).is_used
        {
            settings.previous_commands = Some(saved.commands.clone());
        }
        if saved != Some(settings) {
            settings.write(&self.disk, &self.root.join(SETTINGS))?;
        }
        Ok(())
    }

    fn install_found(
        &self,
        wanted: Wanted<'_>,
        options: &Options,
        before: Option<&str>,
    ) -> Result<Change, Error> {
        let options = &self.with_channel(wanted, options)?;
        let github = self.github(PATIENCE);
        match self.decide(&github, wanted, options, before)? {
            Decision::Install { build, note, .. } => {
                let program = self.kept_camera_program(before, &build, options)?;
                let options = Options {
                    cameras: program.map_or_else(|| options.cameras.clone(), Cameras::Ready),
                    ..options.clone()
                };
                let mut change = self.install_build(&github, &build, &options, before)?;
                change.notes.extend(note);
                Ok(change)
            }
            Decision::Stay { version, reason } => {
                self.complete(&version, before.is_none(), reason, options)
            }
        }
    }

    /// Does what was asked for although no version has to be installed for that.
    fn complete(
        &self,
        name: &str,
        activate: bool,
        reason: String,
        options: &Options,
    ) -> Result<Change, Error> {
        let saved = self.saved()?;
        let mut settings = self.chosen_settings(options)?;
        let mut notes = vec![reason];
        notes.extend(self.other_directory(saved.as_ref(), &settings));
        let manifest = read_manifest(&self.versions().path(name))?;
        self.commands(&settings).check(manifest.commands())?;
        self.save_commands(saved.as_ref(), &mut settings)?;
        let created = self.switch(name, activate, &manifest, &settings)?;
        if activate {
            notes.push("this version is active again".to_owned());
        }
        notes.extend(created.iter().map(|path| is_back(path)));
        self.finish_settings(saved.as_ref(), &mut settings, options, &mut notes);
        Ok(Change {
            active: Some(name.to_owned()),
            notes,
        })
    }

    fn install_build(
        &self,
        github: &GitHub<'_>,
        build: &Build,
        options: &Options,
        before: Option<&str>,
    ) -> Result<Change, Error> {
        if let Some(path) = build.local_path() {
            return self.install_from(&Release::open(path)?, options, before);
        }
        let work = Work::create(&self.disk, &self.root, work::LOADED)?;
        let archive = work.path.join("release.tar.gz");
        github.load(build, &archive)?;
        let release = Release::open(&archive)?;
        let manifest = release.manifest();
        let is_wanted = manifest.commit == build.commit
            && build
                .version
                .as_ref()
                .is_none_or(|version| *version == manifest.version);
        if !is_wanted {
            return Err(Error::Online(format!(
                "GitHub gave version {} from commit {} instead of {}",
                manifest.version,
                &manifest.commit[..12],
                build.name()
            )));
        }
        self.install_from(&release, options, before)
    }

    fn install_from(
        &self,
        release: &Release<'_>,
        options: &Options,
        before: Option<&str>,
    ) -> Result<Change, Error> {
        let versions = self.versions();
        let saved = self.saved()?;
        let mut settings = self.chosen_settings(options)?;
        let commands = self.commands(&settings);
        let mut manifest = release.manifest().clone();
        let mut notes = Vec::new();
        for name in self.installed(before)? {
            notes.extend(self.check_nothing_is_lost(&name, &manifest)?);
        }
        notes.extend(self.other_directory(saved.as_ref(), &settings));
        commands.check(manifest.commands())?;
        // Its files are needed until they are copied.
        let work;
        let is_built = settings.cameras && !matches!(options.cameras, Cameras::Ready(_));
        let camera_program = match &options.cameras {
            Cameras::Ready(program) => Some(program.clone()),
            _ if is_built => {
                work = Work::create(&self.disk, &self.root, work::BUILT)?;
                Some(self.build_camera_program(&manifest, &work.path)?)
            }
            _ => None,
        };
        if let Some(program) = &camera_program {
            add_camera_program(program, &mut manifest)?;
        }
        // What an interrupted installation left could fill the disk. Whatever stays
        // is looked at again at the end, and is no reason to refuse a release.
        let _ = versions.prune_except(|name| !is_unfinished_version(name));
        let _ = Settings::remove_unfinished(&self.disk, &self.root.join(SETTINGS));
        let staged = versions.stage(&manifest)?;
        release.copy(&self.disk, &staged)?;
        for name in manifest.commands() {
            let path = staged.join(name);
            probe::check_command(&path, name, &manifest.version, &manifest.commit)?;
        }
        if let Some(program) = &camera_program
            && let Some(record) = manifest.files.get(CAMERA_PROGRAM)
        {
            self.copy_camera_program(program, record, &staged)?;
        }
        // Both before a version is complete, so that one without them shows that they
        // were lost.
        self.disk.create_directories(&settings.commands)?;
        self.save_commands(saved.as_ref(), &mut settings)?;
        let name = versions.add(&staged)?;
        if let Some(program) = &camera_program {
            check_copy(program, &versions.path(&name), &manifest)?;
        }
        if is_built {
            // A recording can have been started since.
            versions.check_nothing_runs()?;
        }
        let is_new = before != Some(&*name);
        self.switch(&name, is_new, &manifest, &settings)?;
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
        self.finish_settings(saved.as_ref(), &mut settings, options, &mut notes);
        if !settings
            .shells
            .iter()
            .any(|block| block.setup().search_path)
        {
            notes.extend(names.iter().find_map(|name| commands.hidden(name)));
        }
        Ok(Change {
            active: Some(name),
            notes,
        })
    }

    /// Makes a complete version the active one and creates the commands that are
    /// missing. Returns those. If that fails, the commands are as before.
    fn switch(
        &self,
        name: &str,
        is_new: bool,
        manifest: &Manifest,
        settings: &Settings,
    ) -> Result<Vec<PathBuf>, Error> {
        let commands = self.commands(settings);
        let created = commands.create_missing(manifest.commands())?;
        if is_new && let Err(error) = self.versions().activate(name) {
            return Err(match error {
                Error::Incomplete { .. } => error,
                error => commands.take_back(&created, error),
            });
        }
        Ok(created)
    }

    fn build_camera_program(&self, manifest: &Manifest, work: &Path) -> Result<PathBuf, Error> {
        check_recorder(manifest).map_err(Error::CameraBuild)?;
        // A build uses all of the computer for minutes, which could cost a
        // recording images.
        self.versions().check_nothing_runs()?;
        let github = self.github(PATIENCE);
        let program = camera::build(&self.computer, &github, manifest, work)?;
        // Before the new programs are asked for their version.
        self.versions().check_nothing_runs()?;
        Ok(program)
    }

    /// Keep the old directory until the change has reached the startup files
    /// and the warning can go out with the result.
    fn finish_settings(
        &self,
        saved: Option<&Settings>,
        settings: &mut Settings,
        options: &Options,
        notes: &mut Vec<String>,
    ) {
        notes.extend(new_channel(saved, settings));
        let mut complete = true;
        for setup in self.shells_to_set_up(saved, settings, options) {
            notes.push(match self.set_up_shell(setup, settings) {
                Ok(file) => format!(
                    "{} is set up in {}. Start a new shell to use it",
                    setup.shell,
                    file.display()
                ),
                Err(error) => {
                    complete = false;
                    format!("{} was not set up: {error}", setup.shell)
                }
            });
        }
        if complete
            && settings.previous_commands.take().is_some()
            && let Err(error) = settings.write(&self.disk, &self.root.join(SETTINGS))
        {
            notes.push(error.to_string());
        }
    }

    fn block(
        &self,
        setup: ShellSetup,
        settings: &Settings,
        before: Option<&Block>,
    ) -> Result<Block, Error> {
        let programs = self.versions().current_link();
        Block::new(setup, &self.computer, &settings.commands, &programs, before)
    }

    /// Writes the block of a shell. The settings come first, so that a block that
    /// exists is always known.
    fn set_up_shell(&self, setup: ShellSetup, settings: &mut Settings) -> Result<PathBuf, Error> {
        let old = settings
            .shells
            .iter()
            .position(|block| block.shell == setup.shell);
        let before = old.map(|index| settings.shells[index].clone());
        let block = self.block(setup, settings, before.as_ref())?;
        let file = block.file.clone();
        let changed = {
            let mut changed = settings.clone();
            match old {
                Some(index) => changed.shells[index] = block.clone(),
                None => changed.shells.push(block.clone()),
            }
            changed
        };
        let path = self.root.join(SETTINGS);
        // First the old text is removed, because only one text can be known.
        if let Some(before) = &before
            && before != &block
        {
            before.remove(&self.disk)?;
        }
        changed.write(&self.disk, &path)?;
        *settings = changed;
        if before.as_ref() != Some(&block) || block.state()? == BlockState::Missing {
            block.write(&self.disk)?;
        }
        Ok(file)
    }

    /// Restores the files of the active version, its commands and what was written
    /// into the startup files of the shells.
    pub fn repair(&self) -> Result<Change, Error> {
        let missing_lock = !exists(&self.root.join(LOCK));
        let (_lock, active) = self.begin()?;
        let is_active = active.is_some();
        let name = self.version_to_repair(active)?;
        let settings = self.usable_settings()?;
        let mut change = match self.inspect(&name, &Options::default(), &settings) {
            Ok((manifest, is_asked)) => {
                let missing = self.switch(&name, !is_active, &manifest, &settings)?;
                let mut notes: Vec<_> = missing.iter().map(|path| is_back(path)).collect();
                if !is_active {
                    notes.push("this version is active again".to_owned());
                }
                if !is_asked {
                    notes.push(NOT_ASKED.to_owned());
                }
                Change {
                    active: Some(name),
                    notes,
                }
            }
            Err(_) => {
                let (build, options) = self.replacement(&name, &settings)?;
                self.change_version(is_active.then_some(&name), |before| {
                    self.install_build(&self.github(PATIENCE), &build, &options, before)
                })
                .map_err(|error| self.repair_error(error, &settings))?
            }
        };
        for block in &settings.shells {
            let file = block.file.display();
            match block.state() {
                Ok(BlockState::Intact) => {}
                Ok(BlockState::Missing) => change.notes.push(match block.write(&self.disk) {
                    Ok(()) => format!("{} is set up again in {file}", block.shell),
                    Err(error) => format!("{} was not set up: {error}", block.shell),
                }),
                Ok(BlockState::Changed) => change.notes.push(changed_block(block)),
                Err(error) => change.notes.push(error.to_string()),
            }
        }
        if missing_lock {
            change.notes.push("the lock file is there again".to_owned());
        }
        if change.notes.is_empty() {
            change.notes.push("everything was in order".to_owned());
        }
        Ok(change)
    }

    /// Compares the files of a version with its manifest, and asks its programs
    /// whether all of them come from the same commit. The second result is whether
    /// they were asked. While a program runs, that could disturb a recording.
    fn examine(&self, name: &str) -> Result<(Manifest, bool), Error> {
        let versions = self.versions();
        let manifest = versions.verify(name)?;
        let is_quiet = versions.check_nothing_runs().is_ok();
        if is_quiet {
            probe::check_programs(&versions.path(name), &manifest)?;
        }
        Ok((manifest, is_quiet))
    }

    /// What a repair must load and whether it can reuse the camera program.
    fn replacement(&self, name: &str, settings: &Settings) -> Result<(Build, Options), Error> {
        if let Ok(manifest) = read_manifest(&self.versions().path(name)) {
            self.commands(settings).check(manifest.commands())?;
        }
        let build = self
            .build_of(&self.github(PATIENCE), name, settings.channel)
            .map_err(|error| self.repair_error(error, settings))?;
        build.check_available(&self.computer)?;
        let mut options = Options::default();
        if let Some(program) = self.kept_camera_program(Some(name), &build, &options)? {
            options.cameras = Cameras::Ready(program);
        }
        Ok((build, options))
    }

    fn repair_error(&self, mut error: Error, settings: &Settings) -> Error {
        if settings.cameras
            && self.computer.sdk.is_some()
            && let Error::Online(text) | Error::Choice(text) | Error::CameraBuild(text) = &mut error
        {
            text.push_str(
                ". To keep the installed camera program if it works, run `unset BASLER_FG_SDK_DIR` \
                 (in fish, `set -e BASLER_FG_SDK_DIR`) and try again",
            );
        }
        error
    }

    /// The build that a version was installed from. It can come from the other channel,
    /// because a newer version stays if the channel changes.
    fn build_of(
        &self,
        github: &GitHub<'_>,
        name: &str,
        channel: Option<Channel>,
    ) -> Result<Build, Error> {
        let (version, commit) = parts_of_name(name);
        let release = || {
            let build = github.release(Some(version))?;
            if build.commit.starts_with(commit) {
                Ok(build)
            } else {
                Err(Error::Online(format!(
                    "{} is not from commit {commit}",
                    build.name()
                )))
            }
        };
        let main = || {
            let full = github.commit(commit)?.ok_or_else(|| {
                Error::Online(format!("GitHub does not know the commit {commit}"))
            })?;
            if !full.starts_with(commit) {
                return Err(Error::Online(format!(
                    "GitHub gave commit {full} instead of {commit}"
                )));
            }
            github.main_build(Some(&full), None)
        };
        match channel {
            Some(Channel::Stable) => release().or_else(|error| main().map_err(|_| error)),
            Some(Channel::Main) => main().or_else(|error| release().map_err(|_| error)),
            None => Err(Error::Choice(format!(
                "version {name} was installed from a file. Install the same file again"
            ))),
        }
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
            .and_then(|source| self.disk.write_new(&copy, source, record, PROGRAM))
            .map_err(|error| match error {
                CopyError::Source(error) => refuse(format!("it cannot be read: {error}")),
                CopyError::Disk(error) => error,
                CopyError::Changed => refuse("it changed while it was copied".to_owned()),
            })
    }

    /// Refuses an update after which a program would be missing. Returns a note if
    /// that cannot be known.
    fn check_nothing_is_lost(&self, active: &str, new: &Manifest) -> Result<Option<String>, Error> {
        // An update also repairs damaged files. The manifest still says which
        // programs there were.
        let old = match read_manifest(&self.versions().path(active)) {
            Ok(old) => old,
            Err(error) => {
                return Ok(Some(format!(
                    "it could not be checked whether the new version lacks something: {error}"
                )));
            }
        };
        match old.commands().find(|name| !new.files.contains_key(*name)) {
            Some(lost) => Err(Error::MissingProgram(lost.to_owned())),
            None => Ok(None),
        }
    }

    /// Removes all versions and commands and the setup of the shells. Files that no
    /// installer created stay.
    pub fn uninstall(&self) -> Result<Change, Error> {
        let (_lock, active) = self.begin()?;
        let versions = self.versions();
        // Fails here if it is not known where the commands are, before anything is
        // changed.
        let settings = self.settings()?;
        settings.shells.iter().try_for_each(Block::check)?;
        versions.check_nothing_runs()?;
        let was_installed =
            self.saved()?.is_some() || !self.installed(active.as_deref())?.is_empty();
        let commands = self.commands(&settings);
        let partly = |error: Error| error.after("only a part of the installation is removed");
        // Keep a working command for a second attempt if a startup file cannot be changed.
        let mut notes = Vec::new();
        notes.extend(previous_commands(&settings));
        for block in &settings.shells {
            match block.remove(&self.disk) {
                Ok(BlockState::Changed) => notes.push(changed_block(block)),
                Ok(_) => {}
                Err(error) => {
                    let problem = format!("{error}. Fix the problem and uninstall again");
                    return Err(Error::Choice(problem).after("the programs and commands were kept"));
                }
            }
        }
        // A directory that cannot be read is named below.
        if commands.own().is_ok() {
            commands.remove_except(&BTreeSet::new()).map_err(partly)?;
        }
        // Looks again for programs, because one can have been started since.
        let left = versions.remove_all().map_err(partly)?;
        notes.extend(left.iter().map(|(name, why)| self.still_there(name, why)));
        notes.extend(self.unknown_blocks(&settings));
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

    /// Names the startup files with lines that only settings which were lost knew.
    fn unknown_blocks(&self, settings: &Settings) -> Vec<String> {
        shell::unknown_blocks(&self.computer, &settings.shells)
            .iter()
            .map(|file| {
                format!(
                    "{} has lines of cam-recorder that this installation does not know, so they \
                     stay. Delete them if you do not need them",
                    file.display()
                )
            })
            .collect()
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

    fn not_installed(&self) -> Error {
        Error::NotInstalled(self.root.clone())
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
        let mut problem = None;
        let settings = self.settings().unwrap_or_else(|error| {
            problem = Some(error);
            Settings::new(self.default_commands.clone())
        });
        if current.is_some() && problem.is_none() {
            problem = self.usable_settings().err();
        }
        let mut commands = Vec::new();
        if let Some(name) = &current
            && problem.is_none()
            // Also if other files of the version are damaged.
            && let Ok(manifest) = read_manifest(&versions.path(name))
        {
            let own = self.commands(&settings);
            for name in manifest.commands() {
                commands.push((own.path(name), own.owner(name.as_ref())?));
            }
        }
        let names = versions.names()?.into_iter();
        let others = names.filter(|name| current.as_ref() != Some(name));
        let running = versions.running()?;
        let hidden = versions.hidden(&running)?;
        Ok(Status {
            channel: settings.channel,
            cameras: settings.cameras,
            sdk: self.sdk(),
            shells: settings
                .shells
                .iter()
                .map(|block| (block.shell, block.file.clone(), block.state()))
                .collect(),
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
            active: current.map(|name| {
                let checked = running::check_lock(&self.root, &versions.path(&name))
                    .and_then(|()| self.examine(&name));
                let (manifest, is_asked) = match checked {
                    Ok((manifest, is_asked)) => (Ok(manifest), is_asked),
                    Err(error) => (Err(error), false),
                };
                Version {
                    name,
                    manifest,
                    is_asked,
                }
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
        work::check(&self.root)?;
        self.versions().check()
    }

    /// The same before a change. Also removes what a killed installer loaded or built.
    fn check_and_clean(&self) -> Result<Option<String>, Error> {
        let active = self.check()?;
        work::remove_all(&self.disk, &self.root)?;
        Ok(active)
    }

    /// Begins to change an installation that exists. Returns the active version.
    fn begin(&self) -> Result<(HeldLock, Option<String>), Error> {
        let lock = self.lock()?;
        Ok((lock, self.check_and_clean()?))
    }

    /// The same for a preview, which creates nothing. Without the file for the lock,
    /// no other process is changing the installation.
    fn look(&self) -> Result<(Option<HeldLock>, Option<String>), Error> {
        let lock = exists(&self.root.join(LOCK))
            .then(|| self.lock())
            .transpose()?;
        Ok((lock, self.check()?))
    }

    /// Keeps other processes from changing the installation. The system releases
    /// the lock when this process ends, however that happens. Before that, nothing
    /// here can be judged, because another process may be changing it.
    fn lock(&self) -> Result<HeldLock, Error> {
        self.lock_with(|path| self.disk.open_lock(path))
    }

    pub(crate) fn lock_with(
        &self,
        mut open: impl FnMut(&Path) -> Result<File, Error>,
    ) -> Result<HeldLock, Error> {
        if !self.root.is_dir() {
            return Err(self.not_installed());
        }
        running::release_version();
        let path = self.root.join(LOCK);
        let failed = |source| Error::disk("lock", &path, source);
        loop {
            let file = open(&path)?;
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

/// What a repair says instead of that everything is in order.
const NOT_ASKED: &str = "the files are intact, but whether the programs work was not checked, \
                         because one of them runs. Repair again when it has ended";

/// The version that a person means, who can also give the name of its tag.
fn number(version: &str) -> &str {
    version.strip_prefix('v').unwrap_or(version)
}

fn ambiguous_version() -> Error {
    Error::Choice(
        "current is missing and several versions remain. Install from a file, name a release or uninstall first"
            .to_owned(),
    )
}

fn previous_commands(settings: &Settings) -> Option<String> {
    settings.previous_commands.as_ref().map(|directory| format!(
        "an earlier installation could not find its commands in {}. Check for links to this installation wherever the commands were moved",
        directory.display()
    ))
}

/// Says that later updates come from another place than before.
fn new_channel(saved: Option<&Settings>, settings: &Settings) -> Option<String> {
    let channel = settings.channel?;
    let is_new = saved.is_some_and(|saved| saved.channel != Some(channel));
    is_new.then(|| format!("later updates come from the channel {channel}"))
}

fn is_back(path: &Path) -> String {
    format!("{} is there again", path.display())
}

fn changed_block(block: &Block) -> String {
    format!(
        "the lines for {} in {} were changed, so they stay as they are",
        block.shell,
        block.file.display()
    )
}

fn check_recorder(manifest: &Manifest) -> Result<(), String> {
    if manifest.commands().any(|name| name == RECORDER) {
        Ok(())
    } else {
        Err(format!("the release has no {RECORDER}, which would use it"))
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
    check_recorder(manifest).map_err(refuse)?;
    let unreadable = |error| refuse(format!("it cannot be read: {error}"));
    if !program.metadata().map_err(unreadable)?.is_file() {
        return Err(refuse("it is not a file".to_owned()));
    }
    let record = FileRecord::of(program).map_err(unreadable)?;
    let program = std::path::absolute(program).map_err(unreadable)?;
    let built = probe::check_camera_program(&program, &manifest.version, &manifest.commit)?;
    if let Some(problem) = camera::incompatible(&built.sdk) {
        return Err(refuse(problem));
    }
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
