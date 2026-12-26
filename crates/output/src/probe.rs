//! Checking a recording directory by using it.

use std::{
    collections::hash_map::RandomState,
    error::Error,
    ffi::OsStr,
    fmt,
    hash::{BuildHasher as _, Hasher as _},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use rustix::fs::Mode;

use crate::{
    directory::{Directory, Gate, Leftover, NotCreated, open_gate},
    staged::Staged,
};

const PREFIX: &str = ".cam-recorder-check-";
const CONTENT: &[u8] = b"cam-recorder output probe\n";
const TEMPORARY_NAME: &str = "probe.incomplete";
const FINAL_NAME: &str = "probe";
const MAX_ATTEMPTS: u32 = 16;

/// A recording directory that passed [`check_output`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputAccess {
    /// The directory that was tried: the recording directory or, if it does not
    /// exist, the closest existing one above it.
    pub probed: PathBuf,
    /// Recording will create the directory and those missing above it.
    pub will_create: bool,
}

/// Why no session can be recorded in a directory.
#[derive(Debug)]
pub enum OutputError {
    /// The directory cannot be reached or created.
    Access {
        directory: PathBuf,
        source: io::Error,
    },
    /// Files cannot be created, synced or hard-linked in it.
    Probe(ProbeError),
    /// The directory of the run cannot be created.
    Run {
        path: PathBuf,
        source: io::Error,
        /// An empty directory that could not be removed again.
        retained: Option<PathBuf>,
    },
}

/// A probe that failed or left something behind.
#[derive(Debug)]
pub struct ProbeError {
    problem: Option<(Phase, io::Error)>,
    leftover: Option<Leftover>,
    directory: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    CreateDirectory,
    Publish,
}

impl ProbeError {
    /// What the probe created and could not remove.
    pub fn retained_path(&self) -> Option<&Path> {
        self.leftover.as_ref().map(|leftover| &*leftover.path)
    }
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let directory = self.directory.display();
        if let Some((phase, error)) = &self.problem {
            match phase {
                Phase::CreateDirectory => {
                    write!(f, "Cannot create a session in {directory}: {error}")?;
                }
                Phase::Publish => write!(
                    f,
                    "Cannot write and hard-link a recording in {directory}: {error}"
                )?,
            }
        }
        if let Some(Leftover { path, source }) = &self.leftover {
            if self.problem.is_some() {
                f.write_str(". ")?;
            }
            write!(
                f,
                "Output probe cleanup failed, retained {}: {source}",
                path.display()
            )?;
        }
        Ok(())
    }
}

impl Error for ProbeError {}

impl From<ProbeError> for OutputError {
    fn from(error: ProbeError) -> Self {
        Self::Probe(error)
    }
}

impl fmt::Display for OutputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Access { directory, source } => write!(
                f,
                "Cannot access recording directory {}: {source}",
                directory.display()
            ),
            Self::Probe(error) => error.fmt(f),
            Self::Run {
                path,
                source,
                retained,
            } => {
                write!(
                    f,
                    "Cannot create recording session {}: {source}",
                    path.display()
                )?;
                match retained {
                    Some(retained) => write!(f, ". {} remains", retained.display()),
                    None => Ok(()),
                }
            }
        }
    }
}

// The messages contain those of the system, so there is no `source`.
impl Error for OutputError {}

/// Finds out whether a session can be recorded in the absolute `directory`,
/// without creating it.
///
/// The probe takes the same steps as a recording: it creates a directory with a
/// file, syncs both, gives the file a second name without overwriting and
/// removes the first one. Then it removes everything that it created. A file
/// system that cannot sync a directory or has no hard links is refused.
pub fn check_output(directory: &Path) -> Result<OutputAccess, OutputError> {
    check_with(directory, &open_gate())
}

pub(crate) fn check_with(directory: &Path, gate: &Gate) -> Result<OutputAccess, OutputError> {
    let (nearest, missing) =
        Directory::open_nearest(directory, gate).map_err(|source| OutputError::Access {
            directory: directory.to_owned(),
            source,
        })?;
    probe(&nearest)?;
    Ok(OutputAccess {
        probed: nearest.path().to_owned(),
        will_create: !missing.is_empty(),
    })
}

pub(crate) fn probe(directory: &Directory) -> Result<(), ProbeError> {
    let fail = |problem, leftover| ProbeError {
        problem,
        leftover,
        directory: directory.path().to_owned(),
    };
    let private = create_private(directory).map_err(|NotCreated { source, leftover }| {
        fail(Some((Phase::CreateDirectory, source)), leftover)
    })?;
    let private = Arc::new(private);
    let (published, emptied) = publish(&private);
    let problem = published.err().map(|error| (Phase::Publish, error));
    let leftover = directory
        .remove_directory(&private)
        .err()
        .map(|leftover| Leftover {
            // A file that stayed is the reason why its directory did.
            source: emptied.err().unwrap_or(leftover.source),
            ..leftover
        });
    if problem.is_none() && leftover.is_none() {
        Ok(())
    } else {
        Err(fail(problem, leftover))
    }
}

fn create_private(directory: &Directory) -> Result<Directory, NotCreated> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        // Creation is exclusive. The number only has to be a different one than
        // that of a probe which runs or was killed.
        let number = RandomState::new().build_hasher().finish();
        let name = format!("{PREFIX}{number:016x}");
        match directory.create_directory(OsStr::new(&name), Mode::RWXU) {
            Err(error)
                if error.source.kind() == io::ErrorKind::AlreadyExists
                    && attempt < MAX_ATTEMPTS => {}
            result => return result,
        }
    }
}

/// Publishes a small file and removes it. Returns the results of both.
fn publish(private: &Arc<Directory>) -> (io::Result<()>, io::Result<()>) {
    let created = Staged::create(private, TEMPORARY_NAME.to_owned(), FINAL_NAME.to_owned());
    let (published, leftover) = match created {
        Ok(mut staged) => {
            let published = staged
                .write(CONTENT)
                .and_then(|()| staged.publish().map_err(|(_, error)| error));
            (published, staged.discard().pop())
        }
        Err(NotCreated { source, leftover }) => (Err(source), leftover),
    };
    let emptied = leftover.map_or(Ok(()), |leftover| Err(leftover.source));
    (published, emptied)
}
