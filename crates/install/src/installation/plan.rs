//! The previews: what a call would do, one sentence each. They change nothing.

use std::path::Path;

use super::{
    Cameras, Installation, NOT_ASKED, Options, PATIENCE, Source, changed_block,
    decision::{Decision, Wanted, older_note},
};
use crate::{
    BlockState, Error, commands::Commands, manifest::Manifest, release::Release,
    settings::Settings, shell::Block, versions::read_manifest,
};

impl Installation {
    /// What [`Self::install`] would do, one sentence each.
    pub fn plan_install(&self, source: &Source, options: &Options) -> Result<Vec<String>, Error> {
        self.plan_change(source, options, true)
    }

    pub(crate) fn plan_update(
        &self,
        version: Option<String>,
        options: &Options,
    ) -> Result<Vec<String>, Error> {
        self.plan_change(&Source::Channel(version), options, false)
    }

    fn plan_change(
        &self,
        source: &Source,
        options: &Options,
        allow_first: bool,
    ) -> Result<Vec<String>, Error> {
        let (_lock, before) = self.look()?;
        let before = before.as_deref();
        if !allow_first && self.installed(before)?.is_empty() {
            return Err(self.not_installed());
        }
        let wanted = match source {
            Source::File(path) => return self.plan_file(path, options, before),
            Source::Loaded(path) => Wanted::Loaded(path),
            Source::Channel(version) => Wanted::new(version),
        };
        let options = &self.with_channel(wanted, options)?;
        let saved = self.saved()?;
        let settings = self.chosen_settings(options)?;
        let mut plan = Vec::new();
        let note = self.other_directory(saved.as_ref(), &settings);
        plan.extend(note.map(|note| format!("say that {note}")));
        let github = self.github(PATIENCE);
        match self.decide(&github, wanted, options, before)? {
            Decision::Install {
                build,
                problem,
                note,
            } => {
                plan.push(match &problem {
                    Some(problem) => format!("install {} again, because {problem}", build.name()),
                    None => format!("install {}", build.name()),
                });
                if problem.is_none() {
                    plan.extend(note.map(|note| format!("go on, although {note}")));
                }
                let is_kept = self.kept_camera_program(before, &build, options)?.is_some();
                plan.extend(self.plan_version(&settings, options, before, is_kept)?);
                // Until the build is loaded we only know the commands it must keep.
                let commands = self.commands(&settings);
                if let Some(path) = build.local_path() {
                    let release = Release::open(path)?;
                    let manifest = release.manifest();
                    for name in self.installed(before)? {
                        self.check_nothing_is_lost(&name, manifest)?;
                    }
                    plan.extend(plan_commands(&commands, manifest)?);
                } else if let Some(name) = before {
                    if let Ok(manifest) = read_manifest(&self.versions().path(name)) {
                        plan.extend(plan_commands(&commands, &manifest)?);
                    }
                } else {
                    plan.push(format!(
                        "create the commands in {}",
                        settings.commands.display()
                    ));
                }
                plan.extend(self.plan_settings(saved.as_ref(), &settings, options));
            }
            Decision::Stay { version, reason } => {
                let manifest = read_manifest(&self.versions().path(&version))?;
                let commands = self.commands(&settings);
                if before.is_none() {
                    plan.push(format!("make version {version} active again"));
                }
                plan.extend(plan_commands(&commands, &manifest)?);
                plan.extend(self.plan_settings(saved.as_ref(), &settings, options));
                plan.push(if plan.is_empty() {
                    format!("change nothing: {reason}")
                } else {
                    format!("install nothing: {reason}")
                });
            }
        }
        Ok(plan)
    }

    fn plan_file(
        &self,
        path: &Path,
        options: &Options,
        before: Option<&str>,
    ) -> Result<Vec<String>, Error> {
        let saved = self.saved()?;
        let settings = self.chosen_settings(options)?;
        let mut plan = Vec::new();
        let note = self.other_directory(saved.as_ref(), &settings);
        plan.extend(note.map(|note| format!("say that {note}")));
        let release = Release::open(path)?;
        let manifest = release.manifest();
        for name in self.installed(before)? {
            plan.extend(older_note(manifest, &name).map(|note| format!("go on, although {note}")));
            let note = self.check_nothing_is_lost(&name, manifest)?;
            plan.extend(note.map(|note| format!("go on, although {note}")));
        }
        let commands = self.commands(&settings);
        plan.push(format!(
            "install version {} from commit {}",
            manifest.version,
            &manifest.commit[..12]
        ));
        plan.extend(plan_commands(&commands, manifest)?);
        plan.extend(self.plan_version(&settings, options, before, false)?);
        plan.extend(self.plan_settings(saved.as_ref(), &settings, options));
        Ok(plan)
    }

    /// What a new version needs and replaces.
    fn plan_version(
        &self,
        settings: &Settings,
        options: &Options,
        before: Option<&str>,
        is_camera_program_kept: bool,
    ) -> Result<Vec<String>, Error> {
        let mut plan = Vec::new();
        let is_given = is_camera_program_kept || matches!(options.cameras, Cameras::Ready(_));
        if settings.cameras && !is_given {
            self.versions().check_nothing_runs()?;
            plan.push("build the camera program, which can take some minutes".to_owned());
        }
        if let Some(before) = before {
            plan.push(format!("remove version {before} when no program uses it"));
        }
        Ok(plan)
    }

    /// What changes besides the version and the commands.
    fn plan_settings(
        &self,
        saved: Option<&Settings>,
        settings: &Settings,
        options: &Options,
    ) -> Vec<String> {
        let mut plan = Vec::new();
        if let Some(saved) = saved {
            if let Some(channel) = settings.channel
                && saved.channel != settings.channel
            {
                plan.push(format!("take later updates from the channel {channel}"));
            }
            if saved.cameras != settings.cameras {
                let cameras = if settings.cameras {
                    "cameras"
                } else {
                    "no cameras"
                };
                plan.push(format!("remember that this computer has {cameras}"));
            }
        }
        for setup in self.shells_to_set_up(saved, settings, options) {
            let old = settings
                .shells
                .iter()
                .find(|block| block.shell == setup.shell);
            plan.push(match self.block(setup, settings, old) {
                Ok(block) => format!("set up {} in {}", setup.shell, block.file.display()),
                Err(error) => format!("say that {} was not set up: {error}", setup.shell),
            });
        }
        plan
    }

    /// What [`Self::repair`] would do, one sentence each.
    pub fn plan_repair(&self) -> Result<Vec<String>, Error> {
        let (lock, active) = self.look()?;
        let is_active = active.is_some();
        let name = self.version_to_repair(active)?;
        let settings = self.usable_settings()?;
        let mut plan = Vec::new();
        if lock.is_none() {
            plan.push("create the missing lock file".to_owned());
        }
        match self.inspect(&name, &Options::default(), &settings) {
            Ok((manifest, is_asked)) => {
                plan.extend(plan_commands(&self.commands(&settings), &manifest)?);
                if !is_active {
                    plan.push(format!("make version {name} active again"));
                }
                if !is_asked {
                    plan.push(format!("say that {NOT_ASKED}"));
                }
            }
            Err(problem) => {
                let (build, options) = self.replacement(&name, &settings)?;
                plan.push(format!("install {} again, because {problem}", build.name()));
                plan.extend(self.plan_version(&settings, &options, None, false)?);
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

    /// What [`Self::uninstall`] would do, one sentence each.
    pub fn plan_uninstall(&self) -> Result<Vec<String>, Error> {
        if !self.root.is_dir() {
            return Err(self.not_installed());
        }
        let (_lock, active) = self.look()?;
        self.versions().check_nothing_runs()?;
        let settings = self.settings()?;
        settings.shells.iter().try_for_each(Block::check)?;
        let mut notes = Vec::new();
        notes.extend(super::previous_commands(&settings));
        if (self.saved()?.is_some() || !self.installed(active.as_deref())?.is_empty())
            && !self.commands(&settings).is_used
        {
            notes.push(self.no_commands_in(&settings));
        }
        let mut plan: Vec<_> = self
            .commands(&settings)
            // One that cannot be read is named below.
            .own()
            .unwrap_or_default()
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
                BlockState::Changed => {
                    notes.push(changed_block(block));
                    continue;
                }
            });
        }
        notes.extend(self.unknown_blocks(&settings));
        plan.extend(notes.iter().map(|note| format!("say that {note}")));
        plan.push(format!("remove the programs in {}", self.root.display()));
        Ok(plan)
    }
}

/// The commands that are missing.
fn plan_commands(commands: &Commands<'_>, manifest: &Manifest) -> Result<Vec<String>, Error> {
    let mut plan = Vec::new();
    for name in manifest.commands() {
        if !commands.is_own(name)? {
            plan.push(format!("create {}", commands.path(name).display()));
        }
    }
    Ok(plan)
}
