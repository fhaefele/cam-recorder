//! Names and files of Recording Segments.

use std::{
    collections::HashSet,
    error::Error,
    fmt,
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use cam_recorder_config::FilenameTemplate;

use crate::{
    directory::{self, Directory, NameState},
    staged::{PublishStep, Staged},
};

const MAX_SUFFIX: u32 = 999;

/// The names that the segments of a run have or will get.
///
/// Names that differ only in case count as equal, so that a run can be copied
/// to a computer that does not tell them apart.
#[derive(Default)]
pub(crate) struct SegmentNames {
    taken: HashSet<String>,
}

impl SegmentNames {
    /// Picks the first free name of `stem`, `stem-001` to `stem-999`.
    pub fn reserve(
        &mut self,
        directory: &Arc<Directory>,
        stem: &str,
    ) -> Result<SegmentReservation, ReserveError> {
        if !is_usable(stem) {
            return Err(ReserveError::Unusable(stem.to_owned()));
        }
        let existing: HashSet<String> = directory
            .names()
            .map_err(|source| ReserveError::Read {
                directory: directory.path().to_owned(),
                source,
            })?
            .iter()
            .map(|name| without_case(&name.to_string_lossy()))
            .collect();
        for suffix in 0..=MAX_SUFFIX {
            let stem = match suffix {
                0 => stem.to_owned(),
                _ => format!("{stem}-{suffix:03}"),
            };
            let reservation = SegmentReservation {
                directory: Arc::clone(directory),
                names: Names::new(&stem),
            };
            let keys = reservation.keys();
            if !keys
                .iter()
                .any(|key| self.taken.contains(key) || existing.contains(key))
            {
                self.taken.extend(keys);
                return Ok(reservation);
            }
        }
        Err(ReserveError::Exhausted)
    }

    pub fn release(&mut self, reservation: SegmentReservation) {
        for key in reservation.keys() {
            self.taken.remove(&key);
        }
    }
}

/// The configuration only produces names that pass. A mistake elsewhere must
/// still not lead out of the run directory or to a finished recording that
/// looks unfinished.
fn is_usable(stem: &str) -> bool {
    !stem.is_empty()
        && stem.len() <= FilenameTemplate::MAX_STEM_BYTES
        && !stem.contains(['/', '\0'])
        && !stem.to_ascii_lowercase().contains(".incomplete")
}

/// Equal for names that only differ in case. Going through both cases also
/// joins letters with several lowercase forms, such as the Greek sigma.
fn without_case(name: &str) -> String {
    name.to_lowercase().to_uppercase()
}

struct Names {
    published: String,
    incomplete: String,
}

impl Names {
    fn new(stem: &str) -> Self {
        Self {
            published: format!("{stem}.h5"),
            incomplete: format!("{stem}.incomplete.h5"),
        }
    }
}

/// Why a Recording Trigger cannot get a file name and has to be rejected.
#[derive(Debug)]
pub enum ReserveError {
    /// The name and all its numbered variants are taken.
    Exhausted,
    /// The text cannot be the name of a recording.
    Unusable(String),
    Read {
        directory: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for ReserveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exhausted => f.write_str("recording filename collision attempts exhausted"),
            Self::Unusable(stem) => write!(f, "{stem:?} cannot be the name of a recording"),
            Self::Read { directory, source } => {
                write!(f, "cannot list {}: {source}", directory.display())
            }
        }
    }
}

impl Error for ReserveError {}

/// The names of a segment whose file does not exist yet.
///
/// Nobody else in this run gets them, also after the reservation is dropped.
/// [`RunDirectory::release`](crate::RunDirectory::release) gives them back.
pub struct SegmentReservation {
    directory: Arc<Directory>,
    names: Names,
}

impl SegmentReservation {
    /// The path of the finished recording, which also identifies the segment.
    pub fn path(&self) -> PathBuf {
        self.directory.path().join(&self.names.published)
    }

    /// The path while the recording is written, and of an unfinished one.
    pub fn incomplete_path(&self) -> PathBuf {
        self.directory.path().join(&self.names.incomplete)
    }

    /// Creates the empty file under its temporary name.
    ///
    /// Fails without changing anything if a file appeared under one of the
    /// names since they were reserved.
    pub fn create(self) -> Result<SegmentFile, CreateError> {
        let created = match self.directory.is_taken(&self.names.published) {
            Ok(false) => Staged::create(&self.directory, self.names.incomplete.clone()),
            Ok(true) => Err(io::ErrorKind::AlreadyExists.into()),
            Err(error) => Err(error),
        };
        match created {
            Ok(staged) => Ok(SegmentFile {
                library_path: directory::handle_path(staged.file()),
                staged,
                name: self.names.published,
            }),
            Err(source) => Err(CreateError {
                path: self.path(),
                source,
            }),
        }
    }

    fn keys(&self) -> [String; 2] {
        [&self.names.published, &self.names.incomplete].map(|name| without_case(name))
    }
}

/// The file of an accepted segment could not be created. Nothing was changed.
#[derive(Debug)]
pub struct CreateError {
    /// The path that the finished recording would have.
    pub path: PathBuf,
    pub source: io::Error,
}

impl fmt::Display for CreateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = self.path.display();
        if self.source.kind() == io::ErrorKind::AlreadyExists {
            write!(f, "recording artifact already exists for {path}")
        } else {
            write!(f, "cannot create the recording {path}: {}", self.source)
        }
    }
}

impl Error for CreateError {}

/// The open file of a segment that is being written.
///
/// Dropping it closes the file and leaves it under its temporary name.
pub struct SegmentFile {
    staged: Staged,
    name: String,
    library_path: PathBuf,
}

impl SegmentFile {
    /// The path of the finished recording, which also identifies the segment.
    pub fn path(&self) -> PathBuf {
        self.staged.directory().path().join(&self.name)
    }

    /// The path of the temporary name, for messages.
    pub fn incomplete_path(&self) -> PathBuf {
        self.staged
            .directory()
            .path()
            .join(self.staged.temporary_name())
    }

    pub fn file(&self) -> &File {
        self.staged.file()
    }

    /// A path for libraries that cannot take an open file, such as HDF5.
    ///
    /// It leads to this very file, even if its name or a directory above was
    /// moved or replaced. The file exists already, so a library has to open or
    /// truncate it. Exclusive creation fails. `H5Fcreate` with `H5F_ACC_TRUNC`
    /// and `H5Fopen` work while the file has a name.
    ///
    /// The path is valid in this process as long as the `SegmentFile` exists.
    /// Close the file in the library before publishing, because only then has
    /// the library written everything.
    pub fn library_path(&self) -> &Path {
        &self.library_path
    }

    /// Makes the finished and verified recording appear under its final name
    /// and returns where it is.
    ///
    /// The file is synced, hard-linked to the final name, which fails if the
    /// name is taken, and loses its temporary name. The directory is synced
    /// after both changes. This can take seconds for a large recording.
    ///
    /// The returned path differs from [`path`](Self::path) if the run directory
    /// was moved.
    pub fn publish(mut self) -> Result<PathBuf, PublishError> {
        let result = self.staged.publish(&self.name);
        self.finish(result)
    }

    /// Stores a recording that stays unfinished under its temporary name and
    /// returns where it is.
    pub fn keep_incomplete(mut self) -> Result<PathBuf, PublishError> {
        let result = self.staged.keep();
        self.finish(result)
    }

    fn finish(self, result: Result<(), (PublishStep, io::Error)>) -> Result<PathBuf, PublishError> {
        match result {
            Ok(()) => Ok(self
                .staged
                .location(&self.name)
                .unwrap_or_else(|| self.path())),
            Err((step, source)) => Err(PublishError {
                step,
                source,
                published: self.staged.state_of(&self.name),
                incomplete: self.staged.state_of(self.staged.temporary_name()),
                data: self.staged.location(&self.name),
                segment: Box::new(self),
            }),
        }
    }
}

impl fmt::Debug for SegmentFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SegmentFile")
            .field("path", &self.path())
            .finish_non_exhaustive()
    }
}

/// A recording whose publication or storage failed, and what its names lead to
/// after the failure.
#[derive(Debug)]
pub struct PublishError {
    pub step: PublishStep,
    pub source: io::Error,
    /// The final name. If it leads to [`NameState::ThisFile`], the recording is
    /// complete and must not be changed any more, although a later step failed.
    pub published: NameState,
    /// The temporary name.
    pub incomplete: NameState,
    /// A path that leads to the data. `None` if no known name does, so that the
    /// data is lost once the file is closed.
    ///
    /// After a failure to sync the file, parts of it may be missing after a
    /// power failure.
    pub data: Option<PathBuf>,
    segment: Box<SegmentFile>,
}

impl PublishError {
    /// Gives back the open file, for example to mark the recording as failed.
    /// `None` if the final name leads to it or might do so.
    pub fn into_unpublished(self) -> Option<SegmentFile> {
        match self.published {
            NameState::Missing | NameState::OtherFile => Some(*self.segment),
            NameState::ThisFile | NameState::Unknown => None,
        }
    }
}

impl fmt::Display for PublishError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { step, source, .. } = self;
        let published = self.segment.path();
        let (published, incomplete) = (published.display(), self.segment.incomplete_path());
        let incomplete = incomplete.display();
        if self.published == NameState::ThisFile {
            write!(f, "recording published to {published}, but ")?;
            return match step {
                PublishStep::RemoveTemporaryName => {
                    write!(f, "could not remove incomplete link {incomplete}: {source}")
                }
                PublishStep::SyncRemoval => write!(
                    f,
                    "incomplete link {incomplete} may return after a power failure: {source}"
                ),
                _ => write!(f, "it may be lost in a power failure: {source}"),
            };
        }
        match step {
            PublishStep::Check => write!(
                f,
                "recording artifact replaced or linked: {incomplete}: {source}"
            )?,
            PublishStep::Link if source.kind() == io::ErrorKind::AlreadyExists => {
                write!(f, "recording artifact already exists for {published}")?;
            }
            _ => write!(f, "cannot store the recording {published}: {source}")?,
        }
        match &self.data {
            Some(path) => write!(f, ". Its data is in {}", path.display()),
            None => f.write_str(". No file name leads to its data any more"),
        }
    }
}

impl Error for PublishError {}
