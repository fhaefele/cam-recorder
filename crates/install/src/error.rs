use std::{error, fmt, io, path::PathBuf};

use crate::{Owner, manifest::ManifestError};

/// Why the installation was not changed as wanted.
///
/// Except for [`Error::Incomplete`], the active version and the commands are
/// the same as before.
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
    CameraProgramNeeded,
    /// The name of a command belongs to somebody else.
    ForeignCommand {
        path: PathBuf,
        owner: Owner,
    },
    /// The installed files were changed or are lost.
    Damaged {
        version: String,
        problem: String,
    },
    /// A path of the installation leads to something that no installer creates.
    Unexpected(PathBuf),
    NotInstalled,
    NoPreviousVersion,
    NoPythonRecorder,
    /// The Python recorder is not where it was when its commands were replaced.
    PythonRecorderGone(PathBuf),
    /// Programs that are running need the files.
    Running(Vec<u32>),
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

    pub(crate) fn manifest(path: impl Into<PathBuf>, error: &ManifestError) -> Self {
        Self::Release {
            path: path.into(),
            problem: error.to_string(),
        }
    }
}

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
            Self::CameraProgramNeeded => f.write_str(
                "the installed version can use cameras, but no camera program was given for the \
                 new one. Build it from the source of the release and pass it with \
                 --camera-program, or pass --without-camera-program",
            ),
            Self::ForeignCommand { path, owner } => {
                write!(f, "{} belongs to {owner}", path.display())?;
                match owner {
                    Owner::Python(_) => f.write_str(
                        ". Pass --replace-python to use the new commands instead. The Python \
                         recorder stays installed, and `cam-recorder-install use python` brings \
                         its commands back",
                    ),
                    _ => f.write_str(". Move it away first if you no longer need it"),
                }
            }
            Self::Damaged { version, problem } => {
                write!(f, "the installed version {version} is damaged: {problem}")
            }
            Self::Unexpected(path) => write!(
                f,
                "{} was not created by this installer, so it stays as it is",
                path.display()
            ),
            Self::NotInstalled => f.write_str("no version is installed"),
            Self::NoPreviousVersion => f.write_str("there is no previous version to go back to"),
            Self::NoPythonRecorder => {
                f.write_str("the commands of a Python recorder were never replaced here")
            }
            Self::PythonRecorderGone(path) => write!(
                f,
                "the Python recorder is no longer installed, {} is missing",
                path.display()
            ),
            Self::Running(processes) => {
                f.write_str("programs of this installation are still running (process")?;
                for process in processes {
                    write!(f, " {process}")?;
                }
                f.write_str("), end them first")
            }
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
            Self::Incomplete { source, .. } => Some(source),
            _ => None,
        }
    }
}
