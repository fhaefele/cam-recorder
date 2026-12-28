//! What a call has to do: which build it wants, how that relates to the installed
//! version, and whether the installed one has everything that is wanted.

use std::{
    cmp::Ordering,
    path::{Path, PathBuf},
};

use semver::Version as Semver;

use super::{Cameras, Installation, Options, PATIENCE, SHORT_PATIENCE, Update, number};
use crate::{
    BlockState, Channel, Error, Sdk, ShellSetup, camera,
    github::{Build, GitHub, Order},
    manifest::{CAMERA_PROGRAM, FileRecord, Manifest},
    ownership::is_file_with,
    probe,
    release::Release,
    settings::Settings,
    versions::{parts_of_name, read_manifest},
};

/// What a call wants to have.
#[derive(Clone, Copy)]
pub(super) enum Wanted<'a> {
    Newest,
    Version(&'a str),
    /// The newest one, which was loaded before.
    Loaded(&'a Path),
}

impl<'a> Wanted<'a> {
    pub(super) fn new(version: &'a Option<String>) -> Self {
        version.as_deref().map_or(Self::Newest, Self::Version)
    }
}

/// How the wanted build relates to the installed version.
enum Found {
    /// It takes the place of the installed one. The note says what is unusual.
    Other {
        build: Build,
        note: Option<String>,
    },
    Installed(Build),
    /// It is older, and nobody has named it.
    Older(Build),
}

pub(super) enum Decision {
    Install {
        build: Build,
        /// Why the installed version is installed again.
        problem: Option<String>,
        note: Option<String>,
    },
    /// The installed version is intact and has everything that is wanted of it.
    Stay { version: String, reason: String },
}

impl Installation {
    /// The options with the channel for this and later updates.
    pub(super) fn with_channel(
        &self,
        wanted: Wanted<'_>,
        options: &Options,
    ) -> Result<Options, Error> {
        let channel = match (wanted, options.channel) {
            (Wanted::Version(_), Some(Channel::Main)) => {
                return Err(Error::Choice(
                    "a version names a release, so it cannot come from the channel main".to_owned(),
                ));
            }
            (Wanted::Version(_), _) => Channel::Stable,
            _ => self.chosen_settings(options)?.channel.ok_or_else(|| {
                Error::Choice(
                    "the programs were installed from a file. Name the channel for updates with \
                     --channel"
                        .to_owned(),
                )
            })?,
        };
        Ok(Options {
            channel: Some(channel),
            ..options.clone()
        })
    }

    /// Decides what a call has to do. A preview uses the same decision. `options` name
    /// the channel.
    pub(super) fn decide(
        &self,
        github: &GitHub<'_>,
        wanted: Wanted<'_>,
        options: &Options,
        before: Option<&str>,
    ) -> Result<Decision, Error> {
        let settings = self.chosen_settings(options)?;
        let installed = self.installed(before)?;
        let before = match installed.as_slice() {
            [] => None,
            [only] => Some(only.as_str()),
            _ if matches!(wanted, Wanted::Version(_)) => None,
            _ => return Err(super::ambiguous_version()),
        };
        let (build, reason) = match self.find(github, wanted, &settings, before)? {
            Found::Other { build, note } => {
                build.check_available(&self.computer)?;
                return Ok(Decision::Install {
                    build,
                    problem: None,
                    note,
                });
            }
            Found::Installed(build) => {
                let reason = format!("{} is already installed", build.name());
                (Some(build), reason)
            }
            Found::Older(build) => (None, older_reason(&build)),
        };
        let version = before.unwrap_or_default().to_owned();
        match self.inspect(&version, options, &settings) {
            Ok(_) => Ok(Decision::Stay { version, reason }),
            Err(problem) => {
                let build = match build {
                    Some(build) => build,
                    None => {
                        let channel = self.saved()?.and_then(|saved| saved.channel);
                        self.build_of(github, &version, channel)?
                    }
                };
                build.check_available(&self.computer)?;
                Ok(Decision::Install {
                    note: Some(format!(
                        "{} was installed again, because {problem}",
                        build.name()
                    )),
                    build,
                    problem: Some(problem),
                })
            }
        }
    }

    /// Looks for the wanted build and compares it with the installed version.
    fn find(
        &self,
        github: &GitHub<'_>,
        wanted: Wanted<'_>,
        settings: &Settings,
        before: Option<&str>,
    ) -> Result<Found, Error> {
        let channel = settings.channel.unwrap_or(Channel::Stable);
        let installed = before.map(parts_of_name);
        let build = match (wanted, channel) {
            (Wanted::Loaded(path), _) => {
                Build::local(channel, Release::open(path)?.manifest(), path)
            }
            (Wanted::Version(name), _) => github.release(Some(number(name)))?,
            (Wanted::Newest, Channel::Stable) => github.release(None)?,
            (Wanted::Newest, Channel::Main) => {
                github.main_build(None, installed.map(|(_, commit)| commit))?
            }
        };
        let (Some(name), Some((old_version, old_commit))) = (before, installed) else {
            return Ok(Found::Other { build, note: None });
        };
        if build.commit.starts_with(old_commit) {
            return Ok(Found::Installed(build));
        }
        let order = build
            .version
            .as_deref()
            .and_then(|new| precedence(new, old_version));
        let is_older = match order {
            Some(Ordering::Less) => true,
            Some(Ordering::Greater) => false,
            _ => match github.order(&build.commit, old_commit) {
                Ok(Order::Newer) => false,
                Ok(Order::Older) => true,
                // Whoever names a release gets it even if GitHub cannot compare it.
                _ if matches!(wanted, Wanted::Version(_)) => {
                    return Ok(Found::Other {
                        note: Some(may_be_older(&build.commit, old_commit)),
                        build,
                    });
                }
                Ok(Order::Diverged) => {
                    let advice = match channel {
                        Channel::Main => {
                            "Uninstall first to change to the main branch, or install from a file"
                        }
                        Channel::Stable => "Name a release with --version or install from a file",
                    };
                    return Err(Error::Choice(format!(
                        "the history of {} has diverged from {old_commit}. {advice}",
                        build.name()
                    )));
                }
                Ok(Order::Unknown) => {
                    return Err(Error::Choice(format!(
                        "GitHub cannot compare {} with {old_commit}. Try again or name a release with --version",
                        build.name()
                    )));
                }
                Err(error) => return Err(error),
            },
        };
        Ok(match wanted {
            Wanted::Version(_) => Found::Other {
                note: is_older.then(|| replaces_newer(&build.name(), name)),
                build,
            },
            _ if is_older => Found::Older(build),
            _ => Found::Other { build, note: None },
        })
    }

    /// The manifest of an installed version, or what is wrong with it. It must be
    /// intact and have the camera program that is wanted. The second result is that of
    /// [`Self::examine`].
    pub(super) fn inspect(
        &self,
        name: &str,
        options: &Options,
        settings: &Settings,
    ) -> Result<(Manifest, bool), String> {
        let (manifest, is_asked) = self.examine(name).map_err(|error| error.to_string())?;
        match self.wrong_camera_program(&manifest, options, settings) {
            Some(problem) => Err(problem),
            None => Ok((manifest, is_asked)),
        }
    }

    fn wrong_camera_program(
        &self,
        manifest: &Manifest,
        options: &Options,
        settings: &Settings,
    ) -> Option<String> {
        let installed = manifest.files.get(CAMERA_PROGRAM);
        if settings.cameras
            && let Some(built) = &manifest.camera_program
            && let Some(problem) = camera::incompatible(&built.sdk)
        {
            return Some(problem);
        }
        // Otherwise the program that is there does.
        let is_sdk_wanted =
            options.cameras == Cameras::Build || self.computer.sdk.is_some() && settings.cameras;
        match (&options.cameras, &manifest.camera_program) {
            (Cameras::Ready(path), _) => {
                let given = FileRecord::of(path).ok();
                (given.is_none() || given.as_ref() != installed)
                    .then(|| "it does not have the camera program that was given".to_owned())
            }
            (Cameras::No, Some(_)) => {
                Some("it has a camera program, which this computer does not need".to_owned())
            }
            (_, None) => settings
                .cameras
                .then(|| "it has no camera program".to_owned()),
            (_, Some(built)) if is_sdk_wanted => {
                let Some(sdk) = self.sdk() else {
                    return Some(Sdk::missing(&self.computer));
                };
                // Two custom SDK directories can both report "unknown". Only
                // an explicit build request should force an otherwise intact
                // program to be rebuilt when their identity cannot be checked.
                if options.cameras == Cameras::Build
                    && sdk.version.is_none()
                    && built.sdk == "unknown"
                {
                    return Some("the selected SDK has no version to compare with the installed camera program".to_owned());
                }
                // As the camera program calls it.
                let wanted = sdk.version.as_deref().unwrap_or("unknown");
                (wanted != built.sdk).then(|| {
                    format!(
                        "its camera program was built with SDK {} and not with {wanted}",
                        built.sdk
                    )
                })
            }
            _ => None,
        }
    }

    /// The camera program of the installed version, if the build is of the same commit
    /// and the program is intact and as wanted. Building it again takes minutes.
    pub(super) fn kept_camera_program(
        &self,
        before: Option<&str>,
        build: &Build,
        options: &Options,
    ) -> Result<Option<PathBuf>, Error> {
        let settings = self.chosen_settings(options)?;
        let Some(name) = before.filter(|name| build.commit.starts_with(parts_of_name(name).1))
        else {
            return Ok(None);
        };
        let directory = self.versions().path(name);
        let Ok(manifest) = read_manifest(&directory) else {
            return Ok(None);
        };
        let program = directory.join(CAMERA_PROGRAM);
        let is_kept = settings.cameras
            && !matches!(options.cameras, Cameras::Ready(_))
            && self
                .wrong_camera_program(&manifest, options, &settings)
                .is_none()
            && manifest
                .files
                .get(CAMERA_PROGRAM)
                .is_some_and(|known| is_file_with(&program, known))
            // It can be intact and not start, after the SDK was replaced.
            && probe::check_camera_program(&program, &manifest.version, &build.commit).is_ok();
        Ok(is_kept.then_some(program))
    }

    /// Looks for an update without changing anything.
    pub fn find_update(&self, version: Option<&str>, options: &Options) -> Result<Update, Error> {
        let before = self.active()?;
        let wanted = version.map_or(Wanted::Newest, Wanted::Version);
        let options = self.with_channel(wanted, options)?;
        let github = self.github(PATIENCE);
        Ok(
            match self.decide(&github, wanted, &options, Some(&before))? {
                Decision::Install {
                    build,
                    problem: None,
                    ..
                } => Update::Available(build.name()),
                Decision::Install {
                    build,
                    problem: Some(problem),
                    ..
                } => Update::Again {
                    build: build.name(),
                    problem,
                },
                Decision::Stay { reason, .. } => Update::None(reason),
            },
        )
    }

    /// The same for somebody who only wants to know the state, and sees elsewhere
    /// whether the installed version is intact.
    pub fn find_update_quickly(&self) -> Result<Update, Error> {
        let before = self.active()?;
        let options = self.with_channel(Wanted::Newest, &Options::default())?;
        let settings = self.chosen_settings(&options)?;
        let github = self.github(SHORT_PATIENCE);
        Ok(
            match self.find(&github, Wanted::Newest, &settings, Some(&before))? {
                Found::Other { build, .. } => Update::Available(build.name()),
                Found::Installed(build) => {
                    Update::None(format!("{} is already installed", build.name()))
                }
                Found::Older(build) => Update::None(older_reason(&build)),
            },
        )
    }

    fn active(&self) -> Result<String, Error> {
        let active = self.versions().current()?;
        active.ok_or_else(|| self.not_installed())
    }

    /// Those that were asked for and are not set up like that yet, and those whose
    /// lines name another directory for the commands than the one that is used now.
    /// What a shell was set up for before stays.
    pub(super) fn shells_to_set_up(
        &self,
        saved: Option<&Settings>,
        settings: &Settings,
        options: &Options,
    ) -> Vec<ShellSetup> {
        let mut setups = options.shells.clone();
        let is_moved = saved.is_some_and(|saved| saved.commands != settings.commands)
            || settings
                .previous_commands
                .as_ref()
                .is_some_and(|old| *old != settings.commands);
        for block in &settings.shells {
            let old = block.setup();
            match setups.iter_mut().find(|setup| setup.shell == old.shell) {
                Some(setup) => {
                    setup.completion |= old.completion;
                    setup.search_path |= old.search_path;
                }
                None if is_moved => setups.push(old),
                None => {}
            }
        }
        setups.retain(|setup| {
            !settings.shells.iter().any(|block| {
                block.shell == setup.shell
                    && block.state().is_ok_and(|state| state == BlockState::Intact)
                    && self
                        .block(*setup, settings, Some(block))
                        .is_ok_and(|new| new == *block)
            })
        });
        setups
    }
}

fn older_reason(build: &Build) -> String {
    format!(
        "the newest one is {}, which is older than the installed version. Only --version installs \
         an older one",
        build.name()
    )
}

fn replaces_newer(new: &str, before: &str) -> String {
    format!("{new} is older than version {before}, which it replaces")
}

fn may_be_older(new: &str, old: &str) -> String {
    format!("commit {} replaces {old} and may be older", &new[..12])
}

/// Files can be installed offline, so only their version numbers tell the order.
pub(super) fn older_note(new: &Manifest, before: &str) -> Option<String> {
    let (version, commit) = parts_of_name(before);
    match precedence(&new.version, version)? {
        Ordering::Less => Some(replaces_newer(&format!("version {}", new.version), before)),
        Ordering::Equal if !new.commit.starts_with(commit) => {
            Some(may_be_older(&new.commit, commit))
        }
        _ => None,
    }
}

fn precedence(new: &str, old: &str) -> Option<Ordering> {
    Some(
        Semver::parse(new)
            .ok()?
            .cmp_precedence(&Semver::parse(old).ok()?),
    )
}
