//! The commands that keep an installation in order, as `cam-recorder self` and
//! `cam-recorder-install` offer them.

#[cfg(not(target_os = "linux"))]
use std::process::ExitCode;

use clap::{Args, Subcommand};

use crate::Channel;

#[derive(Clone, Debug, Subcommand)]
pub enum Maintenance {
    /// Show and check what is installed, and look for an update
    ///
    /// Works without a network. Then it only cannot tell whether an update exists.
    Status,
    /// Install the newest version
    ///
    /// If anything fails or the update is interrupted, the installed version stays
    /// active. Programs that are running keep their version until they end.
    ///
    /// On a computer with cameras, the camera program is first built from the
    /// source of the new version. That can take some minutes and needs Rust, the
    /// Framegrabber SDK 5.11.10 or later and a few hundred megabytes of temporary
    /// space below ~/.local/share. A build could disturb a recording, so the
    /// installer refuses to build while a program of cam-recorder runs.
    Update(UpdateArguments),
    /// Restore programs, commands and shell setup of the installed version
    ///
    /// Lines in startup files that you have changed stay as they are.
    Repair(ChangeArguments),
    /// Remove the programs, their commands and the setup of the shells
    ///
    /// Recordings and session files stay, wherever they are.
    Uninstall {
        /// Do not ask whether you are sure
        #[arg(long)]
        yes: bool,
        #[command(flatten)]
        change: ChangeArguments,
    },
}

#[derive(Clone, Debug, Args)]
pub struct ChangeArguments {
    /// Show what would be done, and change nothing
    #[arg(long)]
    pub dry_run: bool,
    /// Never ask. What needs your consent then needs an option
    #[arg(long)]
    pub non_interactive: bool,
}

#[derive(Clone, Debug, Args)]
pub struct UpdateArguments {
    /// Only say whether there is an update
    #[arg(long, conflicts_with = "dry_run")]
    check: bool,
    /// Where this and later updates come from, instead of the installed channel
    ///
    /// If the installed version is newer than what the channel has, it stays until
    /// the channel has a newer one.
    #[arg(long, value_enum)]
    channel: Option<Channel>,
    /// Install this release, which can also be an earlier one
    ///
    /// Later updates then come from the channel stable, also if this release is
    /// already installed.
    #[arg(long, value_name = "VERSION")]
    version: Option<String>,
    #[command(flatten)]
    cameras: CameraArguments,
    #[command(flatten)]
    change: ChangeArguments,
}

#[derive(Clone, Copy, Debug, Args)]
pub struct CameraArguments {
    /// This computer records with cameras, so build the camera program here
    ///
    /// Every later version gets one as well. Needs Rust from rustup.rs and
    /// Framegrabber SDK 5.11.10 or later. To choose a particular SDK, set
    /// BASLER_FG_SDK_DIR to its absolute path.
    #[arg(long, conflicts_with = "no_cameras")]
    pub cameras: bool,
    /// This computer has no cameras. Recordings can still be inspected and played
    #[arg(long)]
    pub no_cameras: bool,
}

#[cfg(not(target_os = "linux"))]
impl Maintenance {
    /// `program` is what the operator has called.
    pub fn run(&self, program: &str) -> ExitCode {
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr(),
            "{program}: error: on this system only cam-recorder-viewer is available. Replace its \
             file with the one of the new release"
        );
        ExitCode::FAILURE
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) use linux::update;
#[cfg(target_os = "linux")]
pub use linux::{Report, ask, finish, plan};

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        fmt::Write as _,
        fs::File,
        io::{self, BufRead, BufReader, ErrorKind, Write as _},
        process::ExitCode,
    };

    use super::{CameraArguments, Maintenance, UpdateArguments};
    use crate::{
        BlockState, Cameras, Change, Error, Installation, Options, Owner, Status, Update, Version,
        camera, commands::invocation, running,
    };

    /// What the operator reads, and whether everything is in order.
    pub type Report = Result<(String, bool), Error>;

    impl Maintenance {
        /// `program` is what the operator has called, for example
        /// `cam-recorder self`.
        pub fn run(&self, program: &str) -> ExitCode {
            // Asking for the state or for a preview needs none of its files, and
            // other programs that hold the version are visible then.
            running::release_version();
            finish(program, self.is_change(), self.report(program))
        }

        fn is_change(&self) -> bool {
            match self {
                Self::Status => false,
                Self::Update(arguments) => !arguments.check && !arguments.change.dry_run,
                Self::Repair(change) | Self::Uninstall { change, .. } => !change.dry_run,
            }
        }

        fn report(&self, program: &str) -> Report {
            let installation = Installation::of_this_user()?;
            let name = program.trim_end_matches(" self");
            let mut recommendation = invocation(name, &running::this_program()?);
            recommendation.push_str(&program[name.len()..]);
            let program = &recommendation;
            match self {
                Self::Status => status(&installation, program),
                Self::Update(arguments) => update(&installation, arguments, program),
                Self::Repair(change) if change.dry_run => Ok(plan(&installation.plan_repair()?)),
                Self::Repair(_) => Ok(changed(installation.repair()?)),
                Self::Uninstall { change, .. } if change.dry_run => {
                    Ok(plan(&installation.plan_uninstall()?))
                }
                Self::Uninstall { yes, change } => {
                    if !yes {
                        let text = plan(&installation.plan_uninstall()?).0;
                        let question = format!("{text}Uninstall cam-recorder?");
                        match ask(&question, false, change.non_interactive) {
                            Some(true) => {}
                            Some(false) => return Err(Error::Choice("you said no".to_owned())),
                            None => {
                                return Err(Error::Choice(
                                    "nobody can be asked here. Pass --yes if you are sure"
                                        .to_owned(),
                                ));
                            }
                        }
                    }
                    Ok(changed(installation.uninstall()?))
                }
            }
        }
    }

    impl CameraArguments {
        pub fn choice(self) -> Cameras {
            match (self.cameras, self.no_cameras) {
                (true, _) => Cameras::Build,
                (_, true) => Cameras::No,
                _ => Cameras::Keep,
            }
        }
    }

    impl From<Change> for (String, bool) {
        fn from(change: Change) -> Self {
            changed(change)
        }
    }

    pub(crate) fn update(
        installation: &Installation,
        arguments: &UpdateArguments,
        program: &str,
    ) -> Report {
        let options = Options {
            channel: arguments.channel,
            cameras: arguments.cameras.choice(),
            ..Options::default()
        };
        let version = arguments.version.clone();
        if !arguments.check && !arguments.change.dry_run {
            return Ok(changed(installation.update(version, &options)?));
        }
        if arguments.check {
            let found = installation.find_update(version.as_deref(), &options)?;
            return Ok((update_line(&found, &arguments.command(program)), true));
        }
        Ok(plan(&installation.plan_update(version, &options)?))
    }

    impl UpdateArguments {
        /// The command that does what these arguments only look for.
        fn command(&self, program: &str) -> String {
            let mut command = format!("{program} update");
            if let Some(channel) = self.channel {
                let _ = write!(command, " --channel {channel}");
            }
            if let Some(version) = &self.version {
                let _ = write!(command, " --version {version}");
            }
            if self.cameras.cameras {
                command.push_str(" --cameras");
            }
            if self.cameras.no_cameras {
                command.push_str(" --no-cameras");
            }
            command
        }
    }

    /// `command` installs what was found.
    fn update_line(found: &Update, command: &str) -> String {
        match found {
            Update::Available(build) => {
                format!("update: {build} is available. Install it with `{command}`\n")
            }
            Update::Again { build, problem } => format!(
                "update: none, but `{command}` would install {build} again, because \
                 {problem}\n"
            ),
            Update::None(reason) => format!("update: none, {reason}\n"),
        }
    }

    /// Prints a report and turns it into the result of the program. If a change
    /// failed, the operator also learns that everything works as before.
    pub fn finish(program: &str, is_change: bool, result: Report) -> ExitCode {
        let (text, is_good) = result.unwrap_or_else(|error| {
            let unchanged = match error {
                _ if !is_change => "",
                Error::Incomplete { .. } => "",
                _ => ". No working program or command was changed",
            };
            let _ = writeln!(io::stderr(), "{program}: error: {error}{unchanged}");
            (String::new(), false)
        });
        match io::stdout().write_all(text.as_bytes()) {
            Err(error) if error.kind() != ErrorKind::BrokenPipe => {
                let _ = writeln!(
                    io::stderr(),
                    "{program}: error: cannot write the result: {error}"
                );
                ExitCode::FAILURE
            }
            _ if is_good => ExitCode::SUCCESS,
            _ => ExitCode::FAILURE,
        }
    }

    fn changed(change: Change) -> (String, bool) {
        let mut text = active_line(change.active.as_deref());
        for note in change.notes {
            let _ = writeln!(text, "note: {note}");
        }
        (text, true)
    }

    pub fn plan(steps: &[String]) -> (String, bool) {
        let mut text = String::new();
        for step in steps {
            let _ = writeln!(text, "would {step}");
        }
        if steps.is_empty() {
            text.push_str("would change nothing\n");
        }
        (text, true)
    }

    /// Asks at the terminal, also if the input of this program is a script. `None`
    /// if there is no terminal or nobody should be asked.
    pub fn ask(question: &str, usual: bool, is_forbidden: bool) -> Option<bool> {
        if is_forbidden {
            return None;
        }
        let mut terminal = File::options()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .ok()?;
        let answers = if usual { "[Y/n]" } else { "[y/N]" };
        let mut input = BufReader::new(terminal.try_clone().ok()?);
        loop {
            write!(terminal, "{question} {answers} ").ok()?;
            let mut answer = String::new();
            // Nothing at all means that the terminal is gone.
            if input.read_line(&mut answer).ok()? == 0 {
                return None;
            }
            match answer.trim().to_lowercase().as_str() {
                "" => return Some(usual),
                "y" | "yes" => return Some(true),
                "n" | "no" => return Some(false),
                _ => {}
            }
        }
    }

    fn status(installation: &Installation, program: &str) -> Report {
        let Status {
            active,
            commands,
            running,
            channel,
            cameras,
            sdk,
            shells,
            hidden,
            others,
            problem,
        } = installation.status()?;
        let is_known = problem.is_none();
        let is_damaged = active.is_some() && commands.is_empty() && is_known;
        let mut is_good = active.is_some();
        let mut text = active_line(active.as_ref().map(|version| &*version.name));
        let is_installed = active.is_some();
        if let Some(Version {
            manifest, is_asked, ..
        }) = active
        {
            let detail = match manifest {
                Ok(manifest) => {
                    let camera = manifest.camera_program.map_or_else(
                        || "no camera program".to_owned(),
                        |program| match camera::incompatible(&program.sdk) {
                            Some(problem) => {
                                is_good = false;
                                problem
                            }
                            None => format!("camera program for SDK {}", program.sdk),
                        },
                    );
                    let programs = if is_asked {
                        "and all programs are from this commit"
                    } else {
                        "the programs were not started, because one of them runs"
                    };
                    format!(
                        "commit {}, {camera}\n  all {} files are intact, {programs}",
                        manifest.commit,
                        manifest.files.len()
                    )
                }
                Err(error) => {
                    is_good = false;
                    format!(
                        "error: {error}. Restore it with `{program} repair`, or install the \
                             release again"
                    )
                }
            };
            let _ = writeln!(text, "  {detail}");
        } else {
            let directory = installation.directory().display();
            let _ = writeln!(
                text,
                "  looked in {directory}. XDG_DATA_HOME can lead to another place"
            );
        }
        if let Some(problem) = problem {
            is_good = false;
            let _ = writeln!(
                text,
                "commands, channel, cameras and shells: unknown, {problem}"
            );
        }
        if is_installed && is_known {
            let channel = channel.map_or("none, installed from a file".to_owned(), |channel| {
                channel.to_string()
            });
            let _ = writeln!(text, "channel: {channel}");
        }
        if is_damaged {
            text.push_str("commands: unknown, because the manifest of the version is damaged\n");
        }
        for (path, owner) in commands {
            is_good &= owner == Owner::ThisInstallation;
            let path = path.display();
            let _ = match owner {
                Owner::Nobody => writeln!(
                    text,
                    "command: {path} is missing. Restore it with `{program} repair`"
                ),
                owner => writeln!(text, "command: {path} belongs to {owner}"),
            };
        }
        for (shell, file, state) in shells {
            let state = match state {
                Ok(BlockState::Intact) => "set up".to_owned(),
                Ok(BlockState::Missing) => {
                    format!("no longer set up, `{program} repair` restores it")
                }
                Ok(BlockState::Changed) => "changed by you".to_owned(),
                Err(error) => format!("error: {error}"),
            };
            let _ = writeln!(text, "{shell}: {state} in {}", file.display());
        }
        if is_known {
            let cameras = if cameras {
                "used here"
            } else {
                "not used here"
            };
            let _ = writeln!(text, "cameras: {cameras}");
        }
        is_good &= !cameras || sdk.is_some();
        let _ = match sdk {
            Some(sdk) => writeln!(
                text,
                "SDK: version {} in {}",
                sdk.version.as_deref().unwrap_or("unknown"),
                sdk.directory.display()
            ),
            None => writeln!(
                text,
                "SDK: no suitable Framegrabber SDK found. Only camera use needs 5.11.10 or later. Check BASLER_FG_SDK_DIR"
            ),
        };
        for running in running {
            let _ = writeln!(
                text,
                "running: process {} with {}",
                running.process, running.version
            );
        }
        for version in hidden {
            let _ = writeln!(
                text,
                "running: a program with {version}, whose process Linux hides"
            );
        }
        for version in others {
            let _ = writeln!(
                text,
                "other version: {}. {}",
                version.directory.display(),
                version.next_step()
            );
        }
        if is_installed && channel.is_some() {
            // Without a network this is no problem of the installation.
            text.push_str(&match installation.find_update_quickly() {
                Ok(found) => update_line(&found, &format!("{program} update")),
                Err(error) => format!("update: unknown, {error}\n"),
            });
        }
        Ok((text, is_good))
    }

    fn active_line(name: Option<&str>) -> String {
        format!("active: {}\n", name.unwrap_or("none"))
    }
}
