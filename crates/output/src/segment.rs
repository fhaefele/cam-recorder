//! Names and files of Recording Segments.

use std::{
    collections::HashSet,
    error::Error,
    fmt,
    fs::{File, Metadata},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use cam_recorder_config::FilenameTemplate;

use crate::{
    directory::{self, Directory, NameState, NotCreated, Retained, write_retained},
    run::KeptReason,
    staged::{Failure, Goal, NotStored, PublishStep, Staged},
    state::{DataLocation, FileState, Published},
};

const MAX_SUFFIX: u32 = 999;

/// The names that the segments of a run have or will get.
///
/// Names that differ only in case count as equal, so that a run can be copied
/// to a computer that does not tell them apart.
#[derive(Default)]
pub(crate) struct SegmentNames {
    taken: HashSet<String>,
    /// Whether the file of a segment was created. Each reservation has a copy.
    used: Arc<AtomicBool>,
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
            .reservation_names()
            .map_err(|source| ReserveError::Read {
                directory: directory.current_path(),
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
                used: Arc::clone(&self.used),
            };
            let keys = reservation.keys();
            if keys
                .iter()
                .any(|key| self.taken.contains(key) || existing.contains(key))
            {
                continue;
            }
            // Another program may have taken the name since.
            match reservation.is_free() {
                Ok(true) => {
                    self.taken.extend(keys);
                    return Ok(reservation);
                }
                Ok(false) => {}
                Err(source) => {
                    return Err(ReserveError::Unavailable {
                        path: reservation.current_path(),
                        source,
                    });
                }
            }
        }
        Err(ReserveError::Exhausted)
    }

    pub fn release(&mut self, reservation: SegmentReservation) {
        if !Arc::ptr_eq(&self.used, &reservation.used) {
            return;
        }
        for key in reservation.keys() {
            self.taken.remove(&key);
        }
    }

    /// Why the run has to stay, if it has or may still get the file of a
    /// segment.
    pub fn in_use(&mut self) -> Option<KeptReason> {
        // Without other owners nobody can set it any more.
        let is_reserved = Arc::get_mut(&mut self.used).is_none();
        if self.used.load(Ordering::Relaxed) {
            Some(KeptReason::Recorded)
        } else {
            is_reserved.then_some(KeptReason::Reserved)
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
    /// The run directory cannot be listed.
    Read {
        directory: PathBuf,
        source: io::Error,
    },
    /// The file could not be created, for example because the run directory was
    /// deleted or the file system does not allow such a long name.
    Unavailable {
        /// The path that the finished recording would have.
        path: PathBuf,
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
            Self::Unavailable { path, source } => {
                write!(
                    f,
                    "cannot create the recording {}: {source}",
                    path.display()
                )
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
    used: Arc<AtomicBool>,
}

impl SegmentReservation {
    /// The path of the finished recording, which also identifies the segment.
    ///
    /// It stays the same if the run directory is moved. Results and errors have
    /// the path where things are then.
    pub fn path(&self) -> PathBuf {
        self.directory.path().join(&self.names.published)
    }

    /// The path while the recording is written, and of an unfinished one.
    pub fn incomplete_path(&self) -> PathBuf {
        self.directory.path().join(&self.names.incomplete)
    }

    /// Where the finished recording would be now.
    fn current_path(&self) -> PathBuf {
        self.directory.current_path().join(&self.names.published)
    }

    /// Creates the empty file under its temporary name and syncs the directory,
    /// so that the name survives a power failure.
    ///
    /// Fails without changing anything if a file appeared under one of the
    /// names since they were reserved.
    pub fn create(self) -> Result<SegmentFile, CreateError> {
        self.used.store(true, Ordering::Relaxed);
        let Names {
            published,
            incomplete,
        } = &self.names;
        let created = match self.directory.is_taken(published) {
            Ok(false) => Staged::create(&self.directory, incomplete.clone(), published.clone()),
            Ok(true) => Err(io::Error::from(io::ErrorKind::AlreadyExists).into()),
            Err(error) => Err(error.into()),
        };
        match created {
            Ok(staged) => Ok(SegmentFile {
                library_path: directory::handle_path(staged.file()),
                staged,
            }),
            Err(NotCreated { source, leftovers }) => Err(CreateError {
                path: self.current_path(),
                source,
                retained: leftovers.into_iter().map(|left| left.retained).collect(),
            }),
        }
    }

    /// Whether both names are free now. Fails if the file could not be created,
    /// as far as the system tells without trying it.
    fn is_free(&self) -> io::Result<bool> {
        self.directory.check_writable()?;
        Ok(!self.directory.is_taken(&self.names.incomplete)?
            && !self.directory.is_taken(&self.names.published)?)
    }

    fn keys(&self) -> [String; 2] {
        [&self.names.published, &self.names.incomplete].map(|name| without_case(name))
    }
}

/// The file of an accepted segment could not be created.
#[derive(Debug)]
pub struct CreateError {
    /// The path that the finished recording would have.
    pub path: PathBuf,
    pub source: io::Error,
    /// The empty file of the attempt, if it could not be removed again.
    pub retained: Vec<Retained>,
}

impl fmt::Display for CreateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = self.path.display();
        if self.source.kind() == io::ErrorKind::AlreadyExists {
            write!(f, "recording artifact already exists for {path}")?;
        } else {
            write!(f, "cannot create the recording {path}: {}", self.source)?;
        }
        write_retained(f, &self.retained)
    }
}

impl Error for CreateError {}

/// The open file of a segment that is being written.
///
/// Dropping it closes the file and leaves it under its temporary name.
pub struct SegmentFile {
    staged: Staged,
    library_path: PathBuf,
}

impl SegmentFile {
    /// The path of the finished recording, which also identifies the segment.
    pub fn path(&self) -> PathBuf {
        self.staged.final_path()
    }

    /// The path of the temporary name, for messages.
    pub fn incomplete_path(&self) -> PathBuf {
        self.staged.temporary_path()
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
    /// The temporary name stays if the final one does not lead to the file any
    /// more, and success means that it still did at the end. The returned path
    /// differs from [`path`](Self::path) if the run directory was moved.
    ///
    /// [`sync`](Self::sync) does the same in steps.
    pub fn publish(self) -> Result<PathBuf, PublishError> {
        self.sync()?.give_final_name().finish()
    }

    /// Does what [`publish`](Self::publish) has to do before the file gets its
    /// final name. Only this waits for all of the data.
    pub fn sync(mut self) -> Result<SyncedSegment, PublishError> {
        match self.staged.store() {
            Ok(()) => Ok(SyncedSegment(self)),
            Err(failure) => Err(self.not_stored(failure)),
        }
    }

    /// Stores a recording that stays unfinished under its temporary name and
    /// returns where it is.
    ///
    /// The data is synced even if this fails because of the name.
    pub fn keep_incomplete(mut self) -> Result<PathBuf, PublishError> {
        let result = self.staged.keep();
        result.map_err(|problem| PublishError::new(problem, self))
    }

    fn not_stored(self, failure: Failure) -> PublishError {
        PublishError::new(self.staged.not_stored(failure), self)
    }
}

impl fmt::Debug for SegmentFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SegmentFile")
            .field("path", &self.path())
            .finish_non_exhaustive()
    }
}

/// A finished recording that is on the disk and lacks only its final name.
///
/// Dropping it closes the file and leaves it under its temporary name.
#[derive(Debug)]
pub struct SyncedSegment(SegmentFile);

impl SyncedSegment {
    /// Gives the file its final name without waiting for its data. A failure is
    /// reported by [`NamedSegment::finish`].
    ///
    /// Whether a recording may be published can depend on something that changes
    /// at any time. This step is short enough to be done together with that
    /// decision.
    pub fn give_final_name(mut self) -> NamedSegment {
        let linked = self.0.staged.link();
        NamedSegment {
            segment: self.0,
            linked,
        }
    }

    /// Gives back the file to change it once more.
    pub fn into_file(self) -> SegmentFile {
        self.0
    }
}

/// A recording that has got its final name or could not get it.
///
/// Call [`finish`](Self::finish) in any case. Without it the name may not
/// survive a power failure and the temporary one stays.
#[derive(Debug)]
#[must_use = "only `finish` tells whether the recording is published"]
pub struct NamedSegment {
    segment: SegmentFile,
    linked: Result<(), Failure>,
}

impl NamedSegment {
    /// Makes the final name survive a power failure, takes the temporary one
    /// away and returns where the recording is.
    pub fn finish(self) -> Result<PathBuf, PublishError> {
        self.finish_with_metadata().map(|(path, _)| path)
    }

    /// Like [`finish`](Self::finish), with a best-effort snapshot of the
    /// original file after removing its temporary name. Reading the path
    /// again could observe a different recording.
    pub fn finish_with_metadata(self) -> Result<(PathBuf, Option<Metadata>), PublishError> {
        let Self {
            mut segment,
            linked,
        } = self;
        let result = linked.and_then(|()| segment.staged.settle());
        let result = segment.staged.conclude(Goal::Publish, result);
        match result {
            Ok(path) => Ok((path, segment.file().metadata().ok())),
            Err(problem) => Err(PublishError::new(problem, segment)),
        }
    }
}

/// A recording that could not be published or stored, or not completely.
#[derive(Debug)]
pub struct PublishError {
    /// The step that failed.
    pub step: PublishStep,
    pub source: io::Error,
    /// What is true of the file after the failure.
    pub state: FileState,
    /// Where the run directory was after the failure, if that is known.
    directory: Option<PathBuf>,
    segment: Box<SegmentFile>,
}

impl PublishError {
    fn new(problem: NotStored, segment: SegmentFile) -> Self {
        let NotStored {
            step,
            source,
            state,
            directory,
        } = problem;
        Self {
            step,
            source,
            state,
            directory,
            segment: Box::new(segment),
        }
    }

    /// Gives back the open file, for example to mark the recording as failed.
    /// `None` once the recorder has tried to give it its final name, whatever
    /// came of it.
    ///
    /// Call [`keep_incomplete`](SegmentFile::keep_incomplete) after writing to
    /// it, because the changes are not synced otherwise.
    pub fn into_unpublished(self) -> Option<SegmentFile> {
        // The file remembers it. `state` is only for the reader, who can change
        // it.
        match self.segment.staged.published() {
            Published::No => Some(*self.segment),
            Published::Failed | Published::Yes => None,
        }
    }

    /// What a message calls the file that was `reserved` in the run directory
    /// as it was opened.
    fn describe(&self, reserved: &Path) -> String {
        let name = Path::new(reserved.file_name().unwrap_or_default());
        match &self.directory {
            Some(directory) => directory.join(name).display().to_string(),
            None => format!("{} (reserved as {})", name.display(), reserved.display()),
        }
    }
}

impl fmt::Display for PublishError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            step,
            source,
            state,
            segment,
            ..
        } = self;
        let published = self.describe(&segment.path());
        let incomplete = self.describe(&segment.incomplete_path());
        match state.published {
            Published::Yes => {
                write!(f, "recording published to {published}, but ")?;
                let is_moved =
                    matches!(state.final_name, NameState::Missing | NameState::OtherFile);
                match step {
                    // The temporary name may be the last one, so do not make it
                    // look like a leftover.
                    PublishStep::SyncFinalName
                    | PublishStep::RemoveTemporaryName
                    | PublishStep::SyncRemoval
                        if is_moved =>
                    {
                        write!(
                            f,
                            "this name does not lead to it any more, and storing it did not \
                             finish: {source}"
                        )
                    }
                    PublishStep::SyncFinalName => {
                        write!(f, "this name may not survive a power failure: {source}")
                    }
                    PublishStep::CheckFinalName if state.temporary_name == NameState::ThisFile => {
                        write!(f, "{source}, so {incomplete} was kept on purpose")
                    }
                    PublishStep::RemoveTemporaryName
                        if state.temporary_name == NameState::Missing =>
                    {
                        write!(f, "incomplete link {incomplete} may return: {source}")
                    }
                    PublishStep::RemoveTemporaryName => {
                        write!(f, "could not remove incomplete link {incomplete}: {source}")
                    }
                    PublishStep::SyncRemoval => write!(
                        f,
                        "incomplete link {incomplete} may return after a power failure: {source}"
                    ),
                    _ => source.fmt(f),
                }?;
                if let DataLocation::At(data) = &state.data
                    && data.display().to_string() == published
                {
                    // The message named this path already.
                    return state.durability.fmt(f);
                }
            }
            Published::Failed => {
                let (begin, end) = match state.final_name {
                    NameState::Missing | NameState::OtherFile => (
                        "the recording is complete but does not have its final name",
                        "",
                    ),
                    NameState::ThisFile => (
                        "the recording now has its final name",
                        ", but giving it reported an error",
                    ),
                    NameState::Unknown => (
                        "it is not known whether the complete recording has its final name",
                        "",
                    ),
                };
                write!(f, "{begin} {published}{end}: {source}")?;
            }
            Published::No => match step {
                PublishStep::CheckTemporaryName => write!(
                    f,
                    "recording artifact replaced or linked: {incomplete}: {source}"
                )?,
                PublishStep::Confirm if state.temporary_name == NameState::ThisFile => {
                    write!(
                        f,
                        "unfinished recording {incomplete} was stored, but {source}"
                    )?;
                }
                _ => write!(f, "cannot store the recording {published}: {source}")?,
            },
        }
        state.fmt(f)
    }
}

impl Error for PublishError {}
