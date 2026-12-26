//! Installs, updates and rolls back the programs of cam-recorder.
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

    /// Install, update and roll back the programs of cam-recorder, on Linux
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
    use clap::{Parser, Subcommand, ValueEnum};

    /// Install, update and roll back the programs of cam-recorder
    ///
    /// The programs are installed for this user in ~/.local/share/cam-recorder, or
    /// in XDG_DATA_HOME if that is set, with links in ~/.local/bin. No command
    /// here opens a camera or changes a recording or a session file.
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
            /// Use the commands of the Python recorder that uv installed
            ///
            /// It stays installed. `cam-recorder-install use python` gives its
            /// commands back.
            #[arg(long)]
            replace_python: bool,
        },
        /// Go back to the previous version
        ///
        /// A second rollback returns to the version before the first one.
        Rollback,
        /// Choose which recorder the commands start, without installing anything
        Use { recorder: Recorder },
        /// Show and check what is installed
        Status,
        /// Remove all versions and give the commands of the Python recorder back
        ///
        /// Recordings and session files stay, wherever they are.
        Remove,
    }

    #[derive(Clone, Copy, ValueEnum)]
    enum Recorder {
        /// The Python recorder whose commands were replaced
        Python,
        /// The active version of this installation
        Native,
    }

    pub fn run() -> ExitCode {
        let result = match Program::parse().command {
            Command::Install {
                release,
                camera_program,
                without_camera_program,
                replace_python,
            } => {
                let options = Options {
                    camera_program,
                    without_camera_program,
                    replace_python,
                };
                change(|installation| installation.install(&release, &options))
            }
            Command::Rollback => change(Installation::roll_back),
            Command::Use { recorder } => match recorder {
                Recorder::Python => change(Installation::use_python),
                Recorder::Native => change(Installation::use_native),
            },
            Command::Remove => change(Installation::remove),
            Command::Status => status(),
        };
        let (text, is_good) = result.unwrap_or_else(|error| {
            let unchanged = match error {
                Error::Incomplete { .. } => "",
                _ => ". Nothing was changed",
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
        let mut text = version_line("active", change.active.as_deref());
        text += &version_line("previous", change.previous.as_deref());
        for note in change.notes {
            let _ = writeln!(text, "note: {note}");
        }
        Ok((text, true))
    }

    fn status() -> Report {
        let Status {
            active,
            previous,
            commands,
            running,
        } = Installation::of_this_user()?.status()?;
        let mut is_good = active.is_some();
        let mut text = String::new();
        for (label, version) in [("active", active), ("previous", previous)] {
            text += &version_line(label, version.as_ref().map(|version| &*version.name));
            let Some(Version { manifest, .. }) = version else {
                continue;
            };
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
                    format!("error: {error}")
                }
            };
            let _ = writeln!(text, "  {detail}");
        }
        for (path, owner) in commands {
            // The operator may have chosen the Python recorder.
            is_good &= matches!(owner, Owner::ThisInstallation | Owner::Python(_));
            let _ = writeln!(text, "command: {} belongs to {owner}", path.display());
        }
        for running in running {
            let _ = writeln!(
                text,
                "running: process {} with {}",
                running.process, running.version
            );
        }
        Ok((text, is_good))
    }

    fn version_line(label: &str, name: Option<&str>) -> String {
        format!("{label}: {}\n", name.unwrap_or("none"))
    }
}
