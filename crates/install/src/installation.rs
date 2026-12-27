use std::{
    collections::BTreeSet,
    fs::{File, TryLockError},
    io::ErrorKind,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};

use rustix::fs::{Access, access};
use semver::Version as Semver;
use tempfile::TempDir;

use crate::{
    BlockState, Channel, Error, Owner, Running, Sdk, Shell, ShellSetup, camera,
    commands::{Commands, is_same},
    computer::{self, Computer},
    disk::{CopyError, Disk, HeldLock, PROGRAM},
    error::quoted,
    github::{Build, GitHub, Order},
    manifest::{CAMERA_PROGRAM, FileRecord, Manifest},
    ownership::{exists, is_empty_file, is_file_with},
    probe,
    release::Release,
    running,
    settings::Settings,
    shell::{self, Block},
    versions::{Removal, Versions, is_unfinished_version, parts_of_name, read_manifest},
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
const SHORT_PATIENCE: Duration = Duration::from_secs(5);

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
    /// An error if a file is missing or was changed.
    pub manifest: Result<Manifest, Error>,
}

impl Installation {
    /// The installation in the home directory of this user.
    pub fn of_this_user() -> Result<Self, Error> {
        let computer = Computer::this()?;
        let home = &computer.home;
        let data = computer::absolute("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share"));
        let commands = home.join(".local/bin");
        Ok(Self::new(&data, &commands, computer, Disk::default()))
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

    /// A directory for downloads and builds that is removed at the end.
    fn work_directory(&self) -> Result<TempDir, Error> {
        let parent = &self.computer.temporary;
        tempfile::Builder::new()
            .prefix("cam-recorder-install-")
            .tempdir_in(parent)
            .map_err(|error| Error::disk("create a directory in", parent, error))
    }

    fn versions(&self) -> Versions<'_> {
        Versions {
            root: self.root.clone(),
            disk: &self.disk,
        }
    }

    fn commands(&self, settings: &Settings) -> Commands<'_> {
        Commands {
            directory: settings.commands.clone(),
            current: self.versions().current_link(),
            disk: &self.disk,
        }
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
            None if exists(&versions.current_link()) || versions.has_complete()? => {
                Err(Error::UnknownCommandDirectory(path))
            }
            None => Ok(Settings::new(self.default_commands.clone())),
        }
    }

    /// The settings with everything that was asked for, except the shells.
    fn chosen_settings(&self, options: &Options) -> Result<Settings, Error> {
        let saved = self.saved()?;
        let mut settings = match (saved, &options.commands) {
            (_, None) => self.settings()?,
            (saved, Some(directory)) => {
                let directory = std::path::absolute(directory)
                    .map_err(|error| Error::disk("find", directory, error))?;
                match saved {
                    Some(saved) if is_same(&saved.commands, &directory) => saved,
                    Some(saved) => return Err(Error::OtherCommandDirectory(saved.commands)),
                    None => Settings::new(directory),
                }
            }
        };
        settings.channel = options.channel.or(settings.channel);
        settings.cameras = match options.cameras {
            Cameras::Keep => settings.cameras,
            Cameras::No => false,
            Cameras::Build | Cameras::Ready(_) => true,
        };
        Ok(settings)
    }

    /// Whether nothing is installed yet.
    pub fn is_empty(&self) -> Result<bool, Error> {
        Ok(self.versions().current()?.is_none())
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
        self.change_first(|before| self.install_from(&release, options, before))
    }

    /// The same with the newest build of a channel, or the release with a version.
    pub fn install_from_channel(
        &self,
        version: Option<String>,
        options: &Options,
    ) -> Result<Change, Error> {
        self.change_first(|before| self.install_found(version.as_deref(), options, before))
    }

    /// Changes an installation that may not exist yet.
    fn change_first(
        &self,
        install: impl FnOnce(Option<&str>) -> Result<Change, Error>,
    ) -> Result<Change, Error> {
        self.check()?;
        self.disk.create_directories(&self.root)?;
        let (_lock, before) = self.lock()?;
        self.change_version(before.as_deref(), install)
    }

    /// Installs a newer version from the channel of the installation, or the
    /// version that is named.
    pub fn update(&self, version: Option<String>, options: &Options) -> Result<Change, Error> {
        let (_lock, before) = self.lock()?;
        if before.is_none() {
            return Err(self.not_installed());
        }
        self.change_version(before.as_deref(), |before| {
            self.install_found(version.as_deref(), options, before)
        })
    }

    /// Runs a change of the active version, and removes what it added if it fails.
    fn change_version(
        &self,
        before: Option<&str>,
        install: impl FnOnce(Option<&str>) -> Result<Change, Error>,
    ) -> Result<Change, Error> {
        let versions = self.versions();
        let existing = versions.names()?;
        let result = install(before);
        match &result {
            // The version before is what a power failure could return to.
            Ok(_) | Err(Error::Incomplete { .. }) => {}
            Err(_) => {
                // Without an active version, all of them are remains.
                let is_kept = |name: &str| {
                    before.is_some()
                        && !is_unfinished_version(name)
                        && existing.iter().any(|existing| existing == name)
                };
                let left = versions.prune_except(is_kept);
                if before.is_none() && left.is_ok_and(|left| left.is_empty()) {
                    // What stays is no reason to hide the first error.
                    let _ = self.remove_commands().and_then(|()| self.remove_storage());
                }
            }
        }
        result
    }

    fn install_found(
        &self,
        version: Option<&str>,
        options: &Options,
        before: Option<&str>,
    ) -> Result<Change, Error> {
        let github = self.github(PATIENCE);
        let build = match self.find(&github, version, options, before)? {
            Found::Build(build) => build,
            Found::Nothing(reason) => {
                let mut settings = self.chosen_settings(options)?;
                if self.saved()?.as_ref() != Some(&settings) {
                    settings.write(&self.disk, &self.root.join(SETTINGS))?;
                }
                let mut notes = vec![reason];
                notes.extend(self.set_up_shells(&options.shells, &mut settings));
                return Ok(Change {
                    active: before.map(ToOwned::to_owned),
                    notes,
                });
            }
        };
        let options = Options {
            channel: Some(build.channel),
            ..options.clone()
        };
        self.install_build(&github, &build, &options, before)
    }

    fn install_build(
        &self,
        github: &GitHub<'_>,
        build: &Build,
        options: &Options,
        before: Option<&str>,
    ) -> Result<Change, Error> {
        let work = self.work_directory()?;
        let archive = work.path().join("release.tar.gz");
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

    /// Looks for the build that an update would install.
    fn find(
        &self,
        github: &GitHub<'_>,
        version: Option<&str>,
        options: &Options,
        before: Option<&str>,
    ) -> Result<Found, Error> {
        let saved = self.saved()?;
        let old_channel = saved.as_ref().and_then(|saved| saved.channel);
        let wanted = self.chosen_settings(options)?;
        let channel = match (version, options.channel) {
            (Some(_), Some(Channel::Main)) => {
                return Err(Error::Choice(
                    "a version names a release, so it cannot come from the channel main".to_owned(),
                ));
            }
            (Some(_), _) => Channel::Stable,
            (None, _) => wanted.channel.ok_or_else(|| {
                Error::Choice(
                    "the programs were installed from a file. Name the channel for updates with \
                     --channel"
                        .to_owned(),
                )
            })?,
        };
        let installed = before.map(parts_of_name);
        let build = match channel {
            Channel::Stable => github.release(version.map(|name| name.trim_start_matches('v')))?,
            Channel::Main => github.main_build(None, installed.map(|(_, commit)| commit))?,
        };
        let Some((old_version, old_commit)) = installed else {
            return Ok(Found::Build(build));
        };
        if build.commit.starts_with(old_commit) {
            // Only the camera program is missing.
            return Ok(
                if wanted.cameras && !saved.is_some_and(|saved| saved.cameras) {
                    Found::Build(build)
                } else {
                    Found::Nothing(format!("{} is already installed", build.name()))
                },
            );
        }
        let is_older = match channel {
            Channel::Main => match github.order(&build.commit, old_commit)? {
                Order::Newer => false,
                Order::Older => true,
                Order::Unrelated => {
                    return Err(Error::Choice(format!(
                        "the installed commit {old_commit} is not part of the main branch, so \
                         nothing can be said about what is newer. Uninstall first to change to \
                         the main branch"
                    )));
                }
            },
            // Whoever names a version or changes to this channel wants just that.
            Channel::Stable if version.is_some() || old_channel != Some(channel) => false,
            Channel::Stable => {
                let new = build.version.as_deref().map(Semver::parse);
                matches!((new, Semver::parse(old_version)), (Some(Ok(new)), Ok(old)) if new < old)
            }
        };
        Ok(if is_older {
            Found::Nothing(format!(
                "the newest one is {}, which is older than the installed version",
                build.name()
            ))
        } else {
            Found::Build(build)
        })
    }

    /// Looks for an update without changing anything.
    pub fn find_update(&self, version: Option<&str>, options: &Options) -> Result<Update, Error> {
        self.look_for_update(version, options, PATIENCE)
    }

    /// The same for somebody who only wants to know the state.
    pub fn find_update_quickly(&self) -> Result<Update, Error> {
        self.look_for_update(None, &Options::default(), SHORT_PATIENCE)
    }

    fn look_for_update(
        &self,
        version: Option<&str>,
        options: &Options,
        patience: Duration,
    ) -> Result<Update, Error> {
        let before = self
            .versions()
            .current()?
            .ok_or_else(|| self.not_installed())?;
        let github = self.github(patience);
        Ok(match self.find(&github, version, options, Some(&before))? {
            Found::Build(build) => Update::Available(build.name()),
            Found::Nothing(reason) => Update::None(reason),
        })
    }

    /// What [`Self::install`] would do, one sentence each.
    pub fn plan_install(&self, source: &Source, options: &Options) -> Result<Vec<String>, Error> {
        let before = self.check()?;
        let settings = self.chosen_settings(options)?;
        let mut plan = Vec::new();
        match source {
            Source::File(path) => {
                let release = Release::open(path)?;
                let manifest = release.manifest();
                if let Some(before) = &before
                    && let Some(note) = self.check_nothing_is_lost(before, manifest)?
                {
                    plan.push(format!("go on, although {note}"));
                }
                let commands = self.commands(&settings);
                commands.check(manifest.commands())?;
                plan.push(format!(
                    "install version {} from commit {}",
                    manifest.version,
                    &manifest.commit[..12]
                ));
                plan.extend(plan_commands(&commands, manifest)?);
            }
            Source::Channel(version) => {
                let github = self.github(PATIENCE);
                match self.find(&github, version.as_deref(), options, before.as_deref())? {
                    Found::Build(build) => plan.push(format!("install {}", build.name())),
                    Found::Nothing(reason) => return Ok(vec![format!("change nothing: {reason}")]),
                }
            }
        }
        if settings.cameras && !matches!(options.cameras, Cameras::Ready(_)) {
            plan.push("build the camera program, which can take some minutes".to_owned());
        }
        if let Some(before) = before {
            plan.push(format!("remove version {before} when no program uses it"));
        }
        for setup in &options.shells {
            let old = settings
                .shells
                .iter()
                .find(|block| block.shell == setup.shell);
            let block = Block::new(*setup, &self.computer, &settings.commands, old)?;
            plan.push(format!(
                "set up {} in {}",
                setup.shell,
                block.file.display()
            ));
        }
        Ok(plan)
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
        if let Some(before) = before {
            notes.extend(self.check_nothing_is_lost(before, &manifest)?);
        }
        commands.check(manifest.commands())?;
        // Its files are needed until they are copied.
        let work;
        let camera_program = match &options.cameras {
            Cameras::Ready(program) => Some(program.clone()),
            _ if settings.cameras => {
                work = self.work_directory()?;
                Some(self.build_camera_program(&manifest, work.path())?)
            }
            _ => None,
        };
        if let Some(program) = &camera_program {
            add_camera_program(program, &mut manifest)?;
        }
        // What an interrupted installation left could fill the disk. Whatever stays
        // is looked at again at the end, and is no reason to refuse a release.
        let _ = versions.prune_except(|name| !is_unfinished_version(name));
        let staged = versions.stage(&manifest)?;
        release.copy(&self.disk, &staged)?;
        for name in manifest.commands() {
            probe::check_command(&staged.join(name), name, &manifest.version)?;
        }
        if let Some(program) = &camera_program {
            self.copy_camera_program(program, &manifest, &staged)?;
        }
        // Before a version is complete, so that one without settings shows that they
        // were lost.
        if saved.is_none() {
            settings.write(&self.disk, &self.root.join(SETTINGS))?;
        }
        let name = versions.add(&staged)?;
        if let Some(program) = &camera_program {
            check_copy(program, &versions.path(&name), &manifest)?;
        }
        let is_new = before != Some(&*name);
        self.switch(&name, is_new, &manifest, &settings, saved.as_ref())?;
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
        notes.extend(self.set_up_shells(&options.shells, &mut settings));
        let is_path_set_up = options.shells.iter().any(|setup| setup.search_path);
        if !is_path_set_up {
            notes.extend(names.iter().find_map(|name| commands.hidden(name)));
        }
        Ok(Change {
            active: Some(name),
            notes,
        })
    }

    /// Makes a complete version the active one. If that fails, the commands and the
    /// settings are as before.
    fn switch(
        &self,
        name: &str,
        is_new: bool,
        manifest: &Manifest,
        settings: &Settings,
        saved: Option<&Settings>,
    ) -> Result<(), Error> {
        let path = self.root.join(SETTINGS);
        let commands = self.commands(settings);
        let mut created = Vec::new();
        let mut change = || {
            if saved.is_some_and(|saved| saved != settings) {
                settings.write(&self.disk, &path)?;
            }
            created = commands.create_missing(manifest.commands())?;
            if is_new {
                self.versions().activate(name)?;
            }
            Ok(())
        };
        match change() {
            Ok(()) => Ok(()),
            Err(error @ Error::Incomplete { .. }) => Err(error),
            Err(error) => {
                let error = commands.take_back(&created, error);
                if let Some(saved) = saved.filter(|saved| *saved != settings) {
                    let _ = saved.write(&self.disk, &path);
                }
                Err(error)
            }
        }
    }

    fn build_camera_program(&self, manifest: &Manifest, work: &Path) -> Result<PathBuf, Error> {
        check_recorder(manifest).map_err(Error::CameraBuild)?;
        // A build uses all of the computer for minutes, which could cost a
        // recording images.
        self.versions().check_nothing_runs()?;
        let github = self.github(PATIENCE);
        camera::build(&self.computer, &github, manifest, work)
    }

    fn set_up_shells(&self, setups: &[ShellSetup], settings: &mut Settings) -> Vec<String> {
        let mut notes = Vec::new();
        for setup in setups {
            notes.push(match self.set_up_shell(*setup, settings) {
                Ok(file) => format!(
                    "{} is set up in {}. Start a new shell to use it",
                    setup.shell,
                    file.display()
                ),
                Err(error) => format!("{} was not set up: {error}", setup.shell),
            });
        }
        notes
    }

    /// Writes the block of a shell. The settings come first, so that a block that
    /// exists is always known.
    fn set_up_shell(&self, setup: ShellSetup, settings: &mut Settings) -> Result<PathBuf, Error> {
        let old = settings
            .shells
            .iter()
            .position(|block| block.shell == setup.shell);
        let before = old.map(|index| settings.shells[index].clone());
        let block = Block::new(setup, &self.computer, &settings.commands, before.as_ref())?;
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
        let (_lock, active) = self.lock()?;
        let versions = self.versions();
        let name = active.ok_or_else(|| self.not_installed())?;
        let settings = self.settings()?;
        let mut change = match versions.verify(&name) {
            Ok(manifest) => {
                let commands = self.commands(&settings);
                let missing = commands.create_missing(manifest.commands())?;
                Change {
                    active: Some(name),
                    notes: missing
                        .iter()
                        .map(|path| format!("{} is there again", path.display()))
                        .collect(),
                }
            }
            Err(_) => self.replace_damaged(&name, &settings)?,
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
        if change.notes.is_empty() {
            change.notes.push("everything was in order".to_owned());
        }
        Ok(change)
    }

    fn replace_damaged(&self, name: &str, settings: &Settings) -> Result<Change, Error> {
        let github = self.github(PATIENCE);
        let build = self.build_of(&github, name, settings)?;
        // The camera program takes minutes to build, so an intact one is used
        // again.
        let program = self.versions().path(name).join(CAMERA_PROGRAM);
        let known = read_manifest(&self.versions().path(name)).ok();
        let known = known.and_then(|manifest| manifest.files.get(CAMERA_PROGRAM).cloned());
        let is_intact = known.is_some_and(|known| is_file_with(&program, &known));
        let options = Options {
            cameras: if settings.cameras && is_intact {
                Cameras::Ready(program)
            } else {
                Cameras::Keep
            },
            ..Options::default()
        };
        self.change_version(Some(name), |before| {
            self.install_build(&github, &build, &options, before)
        })
    }

    /// The build that a version was installed from.
    fn build_of(
        &self,
        github: &GitHub<'_>,
        name: &str,
        settings: &Settings,
    ) -> Result<Build, Error> {
        let (version, commit) = parts_of_name(name);
        match settings.channel {
            Some(Channel::Stable) => github.release(Some(version)),
            Some(Channel::Main) => {
                let full = github.commit(commit)?.ok_or_else(|| {
                    Error::Online(format!("GitHub does not know the commit {commit}"))
                })?;
                github.main_build(Some(&full), None)
            }
            None => Err(Error::Choice(format!(
                "version {name} was installed from a file. Install the same file again"
            ))),
        }
    }

    /// What [`Self::repair`] would do, one sentence each.
    pub fn plan_repair(&self) -> Result<Vec<String>, Error> {
        let versions = self.versions();
        let name = self.check()?.ok_or_else(|| self.not_installed())?;
        let settings = self.settings()?;
        let mut plan = Vec::new();
        match versions.verify(&name) {
            Ok(manifest) => {
                plan.extend(plan_commands(&self.commands(&settings), &manifest)?);
            }
            Err(error) => {
                let build = self.build_of(&self.github(PATIENCE), &name, &settings)?;
                plan.push(format!("install {} again, because {error}", build.name()));
            }
        }
        for block in &settings.shells {
            if block.state()? == BlockState::Missing {
                plan.push(format!(
                    "set up {} again in {}",
                    block.shell,
                    block.file.display()
                ));
            }
        }
        Ok(plan)
    }

    fn copy_camera_program(
        &self,
        program: &Path,
        manifest: &Manifest,
        staged: &Path,
    ) -> Result<(), Error> {
        let copy = staged.join(CAMERA_PROGRAM);
        let refuse = |problem: String| Error::OtherCameraProgram {
            path: program.to_owned(),
            problem,
        };
        File::open(program)
            .map_err(CopyError::Source)
            .and_then(|mut source| self.disk.write_new(&copy, &mut source, PROGRAM))
            .map_err(|error| match error {
                CopyError::Source(error) => refuse(format!("it cannot be read: {error}")),
                CopyError::Disk(error) => error,
            })?;
        let copied = FileRecord::of(&copy).map_err(|error| Error::disk("read", &copy, error))?;
        if manifest.files.get(CAMERA_PROGRAM) == Some(&copied) {
            Ok(())
        } else {
            Err(refuse("it changed while it was copied".to_owned()))
        }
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
        let _lock = self.lock()?;
        let versions = self.versions();
        // Fails here if it is not known where the commands are, before anything is
        // changed.
        let settings = self.settings()?;
        settings.shells.iter().try_for_each(Block::check)?;
        versions.check_nothing_runs()?;
        let partly = |error: Error| error.after("only a part of the installation is removed");
        self.remove_commands().map_err(partly)?;
        // Looks again for programs, because one can have been started since.
        let left = versions.remove_all().map_err(partly)?;
        let mut notes: Vec<_> = left
            .iter()
            .map(|(name, why)| self.still_there(name, why))
            .collect();
        let mut is_complete = true;
        for block in &settings.shells {
            match block.remove(&self.disk) {
                Ok(BlockState::Changed) => notes.push(changed_block(block)),
                Ok(_) => {}
                Err(error) => {
                    is_complete = false;
                    notes.push(format!(
                        "the lines for {} were not removed from {}: {error}",
                        block.shell,
                        block.file.display()
                    ));
                }
            }
        }
        notes.extend(self.unknown_blocks(&settings));
        let is_failed = |(_, why): &(String, Removal)| matches!(why, Removal::Failed(_));
        if left.iter().any(is_failed) {
            return Err(partly(Error::NotRemoved(notes)));
        }
        let is_used = |(_, why): &(String, Removal)| matches!(why, Removal::InUse(_));
        if left.iter().any(is_used) {
            notes.push("uninstall again when the programs have ended".to_owned());
        } else if !is_complete {
            // Only the settings know what to remove.
            notes.push("uninstall again when this is solved".to_owned());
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

    /// What [`Self::uninstall`] would do, one sentence each.
    pub fn plan_uninstall(&self) -> Result<Vec<String>, Error> {
        if !self.root.is_dir() {
            return Err(self.not_installed());
        }
        self.check()?;
        self.versions().check_nothing_runs()?;
        let settings = self.settings()?;
        settings.shells.iter().try_for_each(Block::check)?;
        let mut plan: Vec<_> = self
            .commands(&settings)
            .own()?
            .iter()
            .map(|path| format!("remove {}", path.display()))
            .collect();
        for block in &settings.shells {
            plan.push(match block.state()? {
                BlockState::Intact => format!(
                    "remove the lines for {} from {}",
                    block.shell,
                    block.file.display()
                ),
                BlockState::Missing => continue,
                BlockState::Changed => changed_block(block),
            });
        }
        plan.extend(self.unknown_blocks(&settings));
        plan.push(format!("remove the programs in {}", self.root.display()));
        Ok(plan)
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

    /// Removes all commands from the directory in the saved settings, which are
    /// the only ones that know it.
    fn remove_commands(&self) -> Result<(), Error> {
        self.commands(&self.settings()?)
            .remove_except(&BTreeSet::new())
    }

    /// Removes the files around the versions. Returns whether something of
    /// somebody else is still there.
    fn remove_storage(&self) -> Result<bool, Error> {
        self.disk.remove_empty(&self.versions().directory())?;
        Settings::remove(&self.disk, &self.root.join(SETTINGS))?;
        // Whoever waits for this file notices that it is gone, see `lock`.
        self.disk.remove(&self.root.join(LOCK), is_empty_file)?;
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
        let lock = self.root.join(LOCK);
        if exists(&lock) && !is_empty_file(&lock) {
            return Err(Error::Unexpected(lock));
        }
        Settings::check(&self.root.join(SETTINGS))?;
        self.versions().check()
    }

    /// Keeps other processes from changing the installation, and returns the
    /// active version. The system releases the lock when this process ends,
    /// however that happens.
    fn lock(&self) -> Result<(HeldLock, Option<String>), Error> {
        if !self.root.is_dir() {
            return Err(self.not_installed());
        }
        self.check()?;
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
                    let active = self.check()?;
                    return Ok((lock, active));
                }
                Err(error) if error.kind() != ErrorKind::NotFound => return Err(failed(error)),
                _ => {}
            }
        }
    }
}

enum Found {
    Build(Build),
    /// With the reason.
    Nothing(String),
}

/// The commands that are missing.
fn plan_commands(commands: &Commands<'_>, manifest: &Manifest) -> Result<Vec<String>, Error> {
    let mut plan = Vec::new();
    for name in manifest.commands() {
        if commands.owner(name.as_ref())? == Owner::Nobody {
            plan.push(format!("create {}", commands.path(name).display()));
        }
    }
    Ok(plan)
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
