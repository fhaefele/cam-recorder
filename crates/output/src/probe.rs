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

use rustix::{fs::Mode, io::Errno};

use crate::{
    directory::{
        Directory, Gate, Leftover, Nearest, NotCreated, Retained, open_gate, write_retained,
    },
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
        retained: Vec<Retained>,
    },
}

/// A probe that failed or left something behind.
#[derive(Debug)]
pub struct ProbeError {
    problem: Option<(Phase, io::Error)>,
    leftovers: Vec<Leftover>,
    directory: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    CreateDirectory,
    Publish,
}

impl ProbeError {
    /// What the probe created and could not remove.
    pub fn retained(&self) -> impl Iterator<Item = &Retained> {
        self.leftovers.iter().map(|leftover| &leftover.retained)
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
        for (index, Leftover { retained, source }) in self.leftovers.iter().enumerate() {
            if index > 0 || self.problem.is_some() {
                f.write_str(". ")?;
            }
            write!(
                f,
                "Output probe cleanup failed, retained {retained}: {source}"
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
                write_retained(f, retained)
            }
        }
    }
}

// The messages contain those of the system, so there is no `source`.
impl Error for OutputError {}

/// The longest path that Linux gives for an open file.
const MAX_PATH: usize = 4095;
/// `/record-20240229T235959.000042Z/` and the longest name of a file in there.
const MAX_PATH_IN_RECORDINGS: usize = "/record-20240229T235959.000042Z/".len() + 255;

/// Finds out whether a session can be recorded in the absolute `directory`,
/// without creating it.
///
/// Starting a session goes through all of this again, so that it refuses
/// nothing that passed here unless something has changed since. Only creating
/// missing directories comes on top. Their names are tried here as far as that
/// is possible without creating them.
///
/// The probe takes the same steps as a recording: it creates a directory with a
/// file, syncs both, gives the file a second name without overwriting and
/// removes the first one. Then it removes everything that it created. A file
/// system that cannot sync a directory or has no hard links is refused.
///
/// It also syncs the directory and those above it on the same disk, because an
/// earlier run may have created them and have been killed before that.
pub fn check_output(directory: &Path) -> Result<OutputAccess, OutputError> {
    check_with(directory, &open_gate())
}

pub(crate) fn check_with(directory: &Path, gate: &Gate) -> Result<OutputAccess, OutputError> {
    let nearest = open_usable(directory, gate)?;
    Ok(OutputAccess {
        probed: nearest.directory.path().to_owned(),
        will_create: !nearest.missing.is_empty(),
    })
}

/// Opens the closest existing directory of `recordings` if a session can be
/// recorded there. Everything that can refuse a session before it creates
/// something that stays belongs in here.
pub(crate) fn open_usable(recordings: &Path, gate: &Gate) -> Result<Nearest, OutputError> {
    let access = |source| OutputError::Access {
        directory: recordings.to_owned(),
        source,
    };
    // Otherwise a finished recording could not be found by its path.
    if recordings.as_os_str().len() > MAX_PATH - MAX_PATH_IN_RECORDINGS {
        return Err(access(Errno::NAMETOOLONG.into()));
    }
    let nearest = Directory::open_nearest(recordings, gate).map_err(access)?;
    probe(&nearest.directory)?;
    nearest.sync().map_err(access)?;
    Ok(nearest)
}

pub(crate) fn probe(directory: &Directory) -> Result<(), ProbeError> {
    let fail = |problem, leftovers| ProbeError {
        problem,
        leftovers,
        directory: directory.path().to_owned(),
    };
    let private = create_private(directory).map_err(|NotCreated { source, leftovers }| {
        fail(Some((Phase::CreateDirectory, source)), leftovers)
    })?;
    let private = Arc::new(private);
    let (published, left) = publish(&private);
    let problem = published.err().map(|error| (Phase::Publish, error));
    let place = private.current_path();
    let (inside, mut leftovers): (Vec<_>, Vec<_>) = left.into_iter().partition(
        |leftover| matches!(&leftover.retained, Retained::At(path) if path.parent() == Some(&place)),
    );
    if let Err(leftover) = directory.remove_directory(&private) {
        leftovers.push(Leftover {
            // A file that stayed is the reason why its directory did.
            source: match inside.into_iter().next() {
                Some(file) => file.source,
                None => leftover.source,
            },
            ..leftover
        });
    }
    if problem.is_none() && leftovers.is_empty() {
        Ok(())
    } else {
        Err(fail(problem, leftovers))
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

/// Publishes a small file and removes it. Returns what may be left of it.
fn publish(private: &Arc<Directory>) -> (io::Result<()>, Vec<Leftover>) {
    match Staged::create(private, TEMPORARY_NAME.to_owned(), FINAL_NAME.to_owned()) {
        Ok(mut staged) => {
            let published = staged
                .write(CONTENT)
                .and_then(|()| staged.publish().map_err(|error| error.source));
            (published.map(drop), staged.discard())
        }
        Err(NotCreated { source, leftovers }) => (Err(source), leftovers),
    }
}
