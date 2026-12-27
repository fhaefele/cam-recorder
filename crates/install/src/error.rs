use std::{
    error, fmt, io,
    path::{Path, PathBuf},
};

use crate::Owner;

/// Why the installation was not changed as wanted.
///
/// Except for [`Error::Incomplete`], the active version is the same as before, and
/// so are the commands, unless [`Error::NotTakenBack`] names one.
#[derive(Debug)]
pub enum Error {
    /// Another process changes the same installation.
    Busy(PathBuf),
    /// Neither an archive nor a directory with a usable release.
    Release {
        path: PathBuf,
        problem: String,
    },
    /// The release was built for other computers.
    OtherComputer {
        release: String,
        this: String,
    },
    /// A program does not start or is not the one that it should be.
    Program {
        path: PathBuf,
        problem: String,
    },
    /// The camera program does not belong to the recorder of the release.
    OtherCameraProgram {
        path: PathBuf,
        problem: String,
    },
    /// The installed version has a program that the release lacks.
    MissingProgram(String),
    /// GitHub has no suitable build or cannot be asked.
    Online(String),
    /// Something that was asked for makes no sense for this installation.
    Choice(String),
    CameraBuild(String),
    /// The startup file of a shell cannot be changed.
    ShellFile {
        path: PathBuf,
        problem: String,
    },
    /// The name of a command belongs to somebody else.
    ForeignCommand {
        path: PathBuf,
        owner: Owner,
        /// Whether the directory has commands of this installation, so that no other
        /// one can be chosen.
        is_installed: bool,
    },
    /// Commands that were created for a change are still there after it failed.
    NotTakenBack {
        /// Belong to somebody else by now.
        replaced: Vec<PathBuf>,
        /// Could not be removed.
        left: Vec<PathBuf>,
        source: Box<Error>,
    },
    /// The installed files were changed or are lost.
    Damaged {
        version: String,
        problem: String,
    },
    /// A path of the installation leads to something that no installer creates.
    Unexpected(PathBuf),
    /// With the directory of the installation.
    NotInstalled(PathBuf),
    /// The commands were created in another directory than the one asked for.
    OtherCommandDirectory(PathBuf),
    /// The directory with the commands is missing or cannot be read, although a
    /// version is installed.
    MissingCommandDirectory(PathBuf),
    /// The file with the settings is missing, although a version is installed.
    UnknownCommandDirectory(PathBuf),
    /// The file with the settings of the installation cannot be used.
    Settings {
        path: PathBuf,
        problem: String,
    },
    /// Programs that are running need the files.
    Running {
        processes: Vec<u32>,
        /// The versions that programs have locked whose processes are not known.
        hidden: Vec<PathBuf>,
    },
    /// Versions that could not be removed, one sentence each.
    NotRemoved(Vec<String>),
    NoHome,
    Disk {
        action: String,
        path: PathBuf,
        source: io::Error,
    },
    /// A part of the change was made.
    Incomplete {
        done: String,
        source: Box<Error>,
    },
}

impl Error {
    pub(crate) fn disk(
        action: impl Into<String>,
        path: impl Into<PathBuf>,
        source: io::Error,
    ) -> Self {
        Self::Disk {
            action: action.into(),
            path: path.into(),
            source,
        }
    }

    /// Adds what was done before this happened.
    pub(crate) fn after(self, done: impl Into<String>) -> Self {
        Self::Incomplete {
            done: done.into(),
            source: Box::new(self),
        }
    }
}

/// How the installer learns again where its commands are.
const FIND_COMMANDS: &str = "install again and name the directory that has the commands with \
                             --command-directory, usually ~/.local/bin. Also pass the same \
                             --channel and --cameras as before";

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy(root) => write!(
                f,
                "another process is changing the installation in {}, try again when it has ended",
                root.display()
            ),
            Self::Release { path, problem } => write!(f, "{}: {problem}", path.display()),
            Self::OtherComputer { release, this } => write!(
                f,
                "the release is for {release}, but this computer needs {this}"
            ),
            Self::Program { path, problem } => {
                write!(f, "{} cannot be used: {problem}", path.display())
            }
            Self::OtherCameraProgram { path, problem } => write!(
                f,
                "the camera program {} does not fit the recorder: {problem}",
                path.display()
            ),
            Self::MissingProgram(name) => write!(
                f,
                "the release has no {name}, which is installed now. Remove the installation \
                 first if you no longer need it"
            ),
            Self::Online(problem) | Self::Choice(problem) => f.write_str(problem),
            Self::CameraBuild(problem) => {
                write!(f, "the camera program cannot be built: {problem}")
            }
            Self::ShellFile { path, problem } => {
                write!(f, "{} cannot be changed: {problem}", path.display())
            }
            Self::ForeignCommand {
                path,
                owner,
                is_installed,
            } => {
                let next = if *is_installed {
                    "Move it away if you no longer need it. Otherwise uninstall, and install \
                     again with another directory for the commands as --command-directory"
                } else {
                    "Choose another directory for the commands with --command-directory, or \
                     move it away if you no longer need it"
                };
                write!(f, "{} belongs to {owner}. {next}", path.display())
            }
            Self::NotTakenBack {
                replaced,
                left,
                source,
            } => {
                write!(f, "{source}")?;
                for path in left {
                    write!(
                        f,
                        ". The new command {} could not be removed. Delete it if the next \
                         installation does not work either",
                        path.display()
                    )?;
                }
                replaced.iter().try_for_each(|path| {
                    write!(
                        f,
                        ". Somebody else has replaced {} since, so it stays as it is",
                        path.display()
                    )
                })
            }
            Self::Damaged { version, problem } => {
                write!(f, "the installed version {version} is damaged: {problem}")
            }
            Self::Unexpected(path) => write!(
                f,
                "{} was not created by this installer, so it stays as it is. Move \
                 it away and try again",
                path.display()
            ),
            Self::NotInstalled(root) => write!(
                f,
                "no version is installed in {}. XDG_DATA_HOME can lead to another place",
                root.display()
            ),
            Self::OtherCommandDirectory(directory) => write!(
                f,
                "the commands are in {}. Uninstall first to choose another directory",
                directory.display()
            ),
            Self::Settings { path, problem } => write!(
                f,
                "{} cannot be used: {problem}. Move it away, then {FIND_COMMANDS}",
                path.display()
            ),
            Self::MissingCommandDirectory(directory) => write!(
                f,
                "the commands were created in {}, which is missing or cannot be read. If it is on \
                 a disk that is not mounted, mount that. Otherwise install the release again and name a \
                 directory for the commands with --command-directory",
                directory.display()
            ),
            Self::UnknownCommandDirectory(path) => write!(
                f,
                "{} is missing, so it is not known which directory has the commands. To \
                 continue, {FIND_COMMANDS}",
                path.display()
            ),
            Self::Running { processes, hidden } => {
                f.write_str("programs of this installation are still running")?;
                for (index, process) in processes.iter().enumerate() {
                    let before = if index == 0 { ", process" } else { "" };
                    write!(f, "{before} {process}")?;
                }
                f.write_str(". End them first")?;
                for file in hidden {
                    write!(
                        f,
                        ". Linux hides one of them, `sudo fuser -v {}` names it",
                        quoted(file)
                    )?;
                }
                Ok(())
            }
            Self::NotRemoved(versions) => f.write_str(&versions.join(", and ")),
            Self::NoHome => f.write_str("HOME does not name the home directory"),
            Self::Disk {
                action,
                path,
                source,
            } => write!(f, "cannot {action} {}: {source}", path.display()),
            Self::Incomplete { done, source } => write!(f, "{done}, but {source}"),
        }
    }
}

impl error::Error for Error {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Disk { source, .. } => Some(source),
            Self::Incomplete { source, .. } | Self::NotTakenBack { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// A path as an argument that can be copied into a shell.
pub(crate) fn quoted(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}
