//! Installs and updates the programs of cam-recorder.
#![deny(clippy::print_stdout, clippy::print_stderr)]

use std::process::ExitCode;

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    linux::run()
}

#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    use clap::Parser;
    use std::io::Write;

    /// Install and update the programs of cam-recorder, on Linux
    ///
    /// On this system only cam-recorder-viewer is available. Replace its file with
    /// the one of the new release.
    #[derive(Parser)]
    #[command(name = "cam-recorder-install", version)]
    struct Program {
        /// The commands that Linux has, which are all refused here.
        #[arg(hide = true, trailing_var_arg = true, allow_hyphen_values = true)]
        _command: Vec<std::ffi::OsString>,
    }

    Program::parse();
    let _ = writeln!(
        std::io::stderr(),
        "cam-recorder-install: error: on this system only cam-recorder-viewer is available. \
         Replace its file with the one of the new release"
    );
    ExitCode::FAILURE
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        fmt::Write as _,
        io::{self, ErrorKind, Write as _},
        path::PathBuf,
        process::ExitCode,
    };

    use cam_recorder_install::{Change, Error, Installation, Options, Owner, Status, Version};
    use clap::{Parser, Subcommand};

    /// Install and update the programs of cam-recorder
    ///
    /// The programs are installed for this user in
    /// ~/.local/share/cam-recorder-install, or in XDG_DATA_HOME if that is set,
    /// with links in ~/.local/bin. No command here opens a camera or changes a
    /// recording or a session file.
    #[derive(Parser)]
    #[command(name = "cam-recorder-install", version)]
    struct Program {
        #[command(subcommand)]
        command: Command,
    }

    #[derive(Subcommand)]
    enum Command {
        /// Install a release or update to it
        ///
        /// If anything fails or the installation is interrupted, the version that
        /// was active stays active. Programs that are running keep their version
        /// until they end.
        ///
        /// To use cameras, build the camera program from the source of the same
        /// release on this computer and pass it with --camera-program.
        Install {
            /// The archive of the release, or the directory from it
            release: PathBuf,
            /// The camera program that was built on this computer
            #[arg(long, value_name = "FILE")]
            camera_program: Option<PathBuf>,
            /// Update although the new version will not be able to use cameras
            #[arg(long, conflicts_with = "camera_program")]
            without_camera_program: bool,
            /// Where to create the commands, instead of ~/.local/bin
            ///
            /// For the first installation. An update keeps the directory.
            #[arg(long, value_name = "DIRECTORY")]
            command_directory: Option<PathBuf>,
        },
        /// Show and check what is installed
        Status,
        /// Remove the programs and their commands
        ///
        /// Recordings and session files stay, wherever they are.
        Uninstall,
    }

    pub fn run() -> ExitCode {
        let command = Program::parse().command;
        let is_change = !matches!(command, Command::Status);
        if is_change {
            cam_recorder_install::keep_version_in_use();
        }
        let result = match command {
            Command::Install {
                release,
                camera_program,
                without_camera_program,
                command_directory,
            } => {
                let options = Options {
                    camera_program,
                    without_camera_program,
                    commands: command_directory,
                };
                change(|installation| installation.install(&release, &options))
            }
            Command::Uninstall => change(Installation::uninstall),
            Command::Status => status(),
        };
        let (text, is_good) = result.unwrap_or_else(|error| {
            let unchanged = match error {
                _ if !is_change => "",
                Error::Incomplete { .. } => "",
                _ => ". No working program or command was changed",
            };
            let _ = writeln!(
                io::stderr(),
                "cam-recorder-install: error: {error}{unchanged}"
            );
            (String::new(), false)
        });
        match io::stdout().write_all(text.as_bytes()) {
            Err(error) if error.kind() != ErrorKind::BrokenPipe => {
                let _ = writeln!(
                    io::stderr(),
                    "cam-recorder-install: error: cannot write the result: {error}"
                );
                ExitCode::FAILURE
            }
            _ if is_good => ExitCode::SUCCESS,
            _ => ExitCode::FAILURE,
        }
    }

    type Report = Result<(String, bool), Error>;

    fn change(change: impl FnOnce(&Installation) -> Result<Change, Error>) -> Report {
        let installation = Installation::of_this_user()?;
        let change = change(&installation)?;
        let mut text = active_line(change.active.as_deref());
        for note in change.notes {
            let _ = writeln!(text, "note: {note}");
        }
        Ok((text, true))
    }

    fn status() -> Report {
        let installation = Installation::of_this_user()?;
        let Status {
            active,
            commands,
            running,
            hidden,
            others,
            problem,
        } = installation.status()?;
        let mut is_good = active.is_some();
        let mut text = active_line(active.as_ref().map(|version| &*version.name));
        let is_unknown = active.is_some() && commands.is_empty() && problem.is_none();
        if let Some(Version { manifest, .. }) = active {
            let detail = match manifest {
                Ok(manifest) => {
                    let camera = manifest.camera_program.map_or_else(
                        || "no camera program".to_owned(),
                        |program| format!("camera program for SDK {}", program.sdk),
                    );
                    format!("commit {}, {camera}", manifest.commit)
                }
                Err(error) => {
                    is_good = false;
                    format!(
                        "error: {error}. Install the release again to repair it, with \
                         --camera-program if this computer has cameras"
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
            let _ = writeln!(text, "commands: unknown, {problem}");
        }
        if is_unknown {
            text.push_str("commands: unknown, because the manifest of the version is damaged\n");
        }
        for (path, owner) in commands {
            is_good &= owner == Owner::ThisInstallation;
            let path = path.display();
            let _ = match owner {
                Owner::Nobody => writeln!(
                    text,
                    "command: {path} is missing. Install the release again to restore it"
                ),
                owner => writeln!(text, "command: {path} belongs to {owner}"),
            };
        }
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
        Ok((text, is_good))
    }

    fn active_line(name: Option<&str>) -> String {
        format!("active: {}\n", name.unwrap_or("none"))
    }
}
