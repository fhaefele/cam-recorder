//! Installs and updates the programs of cam-recorder.
#![deny(clippy::print_stdout, clippy::print_stderr)]

use std::process::ExitCode;

const NAME: &str = "cam-recorder-install";

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    linux::run()
}

#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    use cam_recorder_install::{Maintenance, version::version};
    use clap::Parser;

    /// Install and update the programs of cam-recorder, on Linux
    ///
    /// On this system only cam-recorder-viewer is available. Replace its file with
    /// the one of the new release.
    #[derive(Parser)]
    #[command(name = "cam-recorder-install", version = version())]
    struct Program {
        /// The commands that Linux has, which are all refused here.
        #[arg(hide = true, trailing_var_arg = true, allow_hyphen_values = true)]
        _command: Vec<std::ffi::OsString>,
    }

    Program::parse();
    Maintenance::Status.run(NAME)
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{path::PathBuf, process::ExitCode};

    use cam_recorder_install::{
        CameraArguments, Cameras, ChangeArguments, Channel, Installation, Maintenance, Options,
        Report, Shell, ShellSetup, Source, ask, finish, plan, version::version,
    };
    use clap::{Args, Parser, Subcommand};

    use super::NAME;

    /// Install and update the programs of cam-recorder
    ///
    /// The programs are installed for this user in
    /// ~/.local/share/cam-recorder-install, or in XDG_DATA_HOME if that is set,
    /// with links in ~/.local/bin. No command here opens a camera or changes a
    /// recording or a session file.
    #[derive(Parser)]
    #[command(name = "cam-recorder-install", version = version())]
    struct Program {
        #[command(subcommand)]
        command: Command,
    }

    #[derive(Subcommand)]
    enum Command {
        /// Install the programs, or update them to a certain release
        ///
        /// If anything fails or the installation is interrupted, the version that
        /// was active stays active. Programs that are running keep their version
        /// until they end.
        Install(Box<Install>),
        /// For install.sh before it chooses an archive.
        #[command(hide = true)]
        SavedChannel,
        #[command(flatten)]
        Maintenance(Maintenance),
    }

    #[derive(Args)]
    struct Install {
        /// The archive of a release or the directory from it, instead of a download
        release: Option<PathBuf>,
        /// Where this version and later updates come from
        ///
        /// By default as before, and stable for the first installation. If the installed
        /// version is newer than what the channel has, it stays.
        #[arg(long, value_enum)]
        channel: Option<Channel>,
        /// Install this release instead of the newest one
        ///
        /// An archive or directory that is given must have this version.
        #[arg(long, value_name = "VERSION")]
        version: Option<String>,
        /// The release is the newest one of the channel, which install.sh has loaded.
        #[arg(long, hide = true, requires = "release", conflicts_with = "version")]
        loaded: bool,
        /// The commit of the workflow run that supplied the archive.
        #[arg(long, hide = true, requires = "loaded")]
        commit: Option<String>,
        #[command(flatten)]
        cameras: CameraArguments,
        /// Use this camera program instead of building one
        ///
        /// It must come from the same commit as the release.
        #[arg(long, value_name = "FILE", conflicts_with_all = ["cameras", "no_cameras"])]
        camera_program: Option<PathBuf>,
        /// Where to create the commands, instead of ~/.local/bin
        ///
        /// For the first installation. An update keeps the directory.
        #[arg(long, value_name = "DIRECTORY")]
        command_directory: Option<PathBuf>,
        /// Set up Tab completion in these shells, separated by commas
        ///
        /// What a shell was set up for before stays.
        #[arg(long, value_enum, value_name = "SHELL", value_delimiter = ',')]
        completion: Vec<Shell>,
        /// Let these shells find the commands, separated by commas
        ///
        /// What a shell was set up for before stays.
        #[arg(long, value_enum, value_name = "SHELL", value_delimiter = ',')]
        search_path: Vec<Shell>,
        #[command(flatten)]
        change: ChangeArguments,
    }

    pub fn run() -> ExitCode {
        cam_recorder_install::keep_version_in_use();
        match Program::parse().command {
            Command::Install(arguments) => {
                let is_change = !arguments.change.dry_run;
                finish(NAME, is_change, install(*arguments))
            }
            Command::SavedChannel => {
                let channel = Installation::of_this_user()
                    .and_then(|installation| installation.saved_channel());
                finish(
                    NAME,
                    false,
                    channel.map(|channel| (format!("{channel}\n"), true)),
                )
            }
            Command::Maintenance(command) => command.run(NAME),
        }
    }

    fn install(arguments: Install) -> Report {
        if let (Some(release), Some(version)) = (&arguments.release, &arguments.version) {
            Installation::check_version(release, version)?;
        }
        if let (Some(release), Some(commit)) = (&arguments.release, &arguments.commit) {
            Installation::check_commit(release, commit)?;
        }
        let installation = Installation::of_this_user()?;
        let is_first = installation.is_empty()?;
        let source = match arguments.release {
            Some(release) if arguments.loaded => Source::Loaded(release),
            Some(release) => Source::File(release),
            None => Source::Channel(arguments.version),
        };
        let channel = match source {
            Source::File(_) => None,
            Source::Loaded(_) | Source::Channel(_) => installation.first_channel()?,
        };
        let mut options = Options {
            commands: arguments.command_directory,
            channel: arguments.channel.or(channel),
            cameras: match arguments.camera_program {
                Some(program) => Cameras::Ready(program),
                None => arguments.cameras.choice(),
            },
            shells: setups(&arguments.completion, &arguments.search_path),
        };
        // A preview shows what happens without any answers.
        let is_silent = arguments.change.non_interactive || arguments.change.dry_run;
        if is_first && !is_silent {
            ask_for_cameras(&installation, &source, &mut options)?;
        }
        if !is_silent && options.shells.is_empty() {
            ask_for_shells(&installation, &mut options)?;
        }
        if arguments.change.dry_run {
            return Ok(plan(&installation.plan_install(&source, &options)?));
        }
        let change = match source {
            Source::File(release) => installation.install(&release, &options)?,
            Source::Loaded(release) => installation.install_loaded(&release, &options)?,
            Source::Channel(version) => installation.install_from_channel(version, &options)?,
        };
        Ok(change.into())
    }

    fn setups(completion: &[Shell], search_path: &[Shell]) -> Vec<ShellSetup> {
        Shell::ALL
            .into_iter()
            .map(|shell| ShellSetup {
                shell,
                completion: completion.contains(&shell),
                search_path: search_path.contains(&shell),
            })
            .filter(|setup| setup.completion || setup.search_path)
            .collect()
    }

    /// Asks only where the answer can be yes: with the SDK and with the recorder.
    fn ask_for_cameras(
        installation: &Installation,
        source: &Source,
        options: &mut Options,
    ) -> Result<(), cam_recorder_install::Error> {
        let (Source::File(release) | Source::Loaded(release)) = source else {
            return Ok(());
        };
        if options.cameras == Cameras::Keep
            && installation.sdk().is_some()
            && Installation::has_recorder(release)?
        {
            let question = "Will this computer record with cameras? Then the camera program is \
                            built here, which can take some minutes.";
            if ask(question, false, false) == Some(true) {
                options.cameras = Cameras::Build;
            }
        }
        Ok(())
    }

    fn ask_for_shells(
        installation: &Installation,
        options: &mut Options,
    ) -> Result<(), cam_recorder_install::Error> {
        let (directory, is_found) = installation.command_directory(options)?;
        for shell in installation.new_shells()? {
            let file = installation.startup_file(shell);
            let completion = format!("Set up Tab completion for {shell} in {}?", file.display());
            let search_path = format!(
                "Let {shell} find the commands in {}, with a line in {}?",
                directory.display(),
                file.display()
            );
            let setup = ShellSetup {
                shell,
                completion: ask(&completion, true, false) == Some(true),
                search_path: !is_found && ask(&search_path, true, false) == Some(true),
            };
            if setup.completion || setup.search_path {
                options.shells.push(setup);
            }
        }
        Ok(())
    }
}
