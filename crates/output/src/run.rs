//! The directory of one recorder run.

use std::{
    error::Error,
    ffi::OsString,
    fmt,
    fs::File,
    io,
    os::unix::fs::FileExt as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use cam_recorder_model::UtcTime;
use rustix::fs::OFlags;
use sha2::{Digest as _, Sha256};

use crate::{
    directory::{
        self, DIRECTORY_MODE, Directory, Fingerprint, Gate, NameState, Nearest, NotCreated,
        Retained, open_gate, what_remains, write_retained,
    },
    probe::{OutputError, open_usable, probe},
    segment::{ReserveError, SegmentNames, SegmentReservation},
    staged::{NotStored, PublishStep, Staged},
    state::{DataLocation, FileState},
};

const LOG_NAME: &str = "runtime.jsonl";
const SETTINGS_NAME: &str = "effective-session.toml";
const MAX_REVISION_ATTEMPTS: u32 = 1024;

/// The new directory of a run, which holds all its files.
///
/// Everything happens in the directory that was created, also if its path leads
/// somewhere else later. [`check_location`](Self::check_location) tells whether
/// it does.
pub struct RunDirectory {
    parent: Directory,
    directory: Arc<Directory>,
    names: SegmentNames,
    log: Option<File>,
    settings: Option<OwnFile>,
}

/// A file of this run and the SHA-256 of what the run wrote into it, if known.
struct OwnFile {
    file: File,
    sha256: Option<[u8; 32]>,
}

/// The settings of a session as stored next to its recordings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedSettings {
    /// At least the requested revision.
    pub revision: u32,
    pub path: PathBuf,
}

/// What became of a run directory that is no longer needed.
#[derive(Debug)]
pub enum Removal {
    Removed,
    /// Nothing was removed.
    Kept(KeptReason),
}

#[derive(Debug)]
pub enum KeptReason {
    /// The file of a segment was created in the run, wherever it is now.
    Recorded,
    /// A reservation still allows to create the file of a segment.
    Reserved,
    /// The directory holds something besides the log and the first settings.
    HoldsOtherFile(OsString),
    /// The log or the settings are not known to be what the run wrote.
    FileChanged(&'static str),
    /// The path no longer leads to the directory that the run created.
    Moved,
    Failed(io::Error),
}

impl RunDirectory {
    /// Creates `record-<time>` in the absolute recording directory, after
    /// creating what is missing of that directory and probing it.
    ///
    /// Never uses an existing directory. If this fails, the run directory does
    /// not exist, or the error names it. The exception is a network file system
    /// that creates the directory and still reports an error: an empty directory
    /// then stays at the path in the message. Directories above it stay.
    pub fn create(recordings: &Path, start: SystemTime) -> Result<Self, OutputError> {
        Self::create_with(recordings, start, &open_gate())
    }

    pub(crate) fn create_with(
        recordings: &Path,
        start: SystemTime,
        gate: &Gate,
    ) -> Result<Self, OutputError> {
        let access = |source| OutputError::Access {
            directory: recordings.to_owned(),
            source,
        };
        // This keeps an unusable file system free of new directories.
        let Nearest {
            directory: mut parent,
            missing,
            ..
        } = open_usable(recordings, gate)?;
        if !missing.is_empty() {
            for name in missing {
                parent = parent.open_or_create_directory(&name).map_err(access)?;
            }
            probe(&parent)?;
        }
        let name = OsString::from(run_name(start.into()));
        let path = recordings.join(&name);
        let fail = |source, leftovers| OutputError::Run {
            path: path.clone(),
            source,
            retained: what_remains(leftovers),
        };
        let directory = parent
            .create_directory(&name, DIRECTORY_MODE)
            .map_err(|NotCreated { source, leftovers }| fail(source, leftovers))?;
        if let Err(source) = parent.sync() {
            let leftover = parent.remove_directory(&directory).err();
            return Err(fail(source, Vec::from_iter(leftover)));
        }
        Ok(Self {
            parent,
            directory: Arc::new(directory),
            names: SegmentNames::default(),
            log: None,
            settings: None,
        })
    }

    pub fn path(&self) -> &Path {
        self.directory.path()
    }

    /// Creates the empty `runtime.jsonl` and opens it for appending.
    pub fn create_log(&mut self) -> Result<File, RunFileError> {
        let fail = |source, leftovers| RunFileError {
            path: self.directory.current_path().join(LOG_NAME),
            source,
            retained: what_remains(leftovers),
        };
        // Reading is only needed to check the content at the end of the run.
        let file = self
            .directory
            .create_file(LOG_NAME, OFlags::RDWR | OFlags::APPEND)
            .map_err(|NotCreated { source, leftovers }| fail(source, leftovers))?;
        match file.try_clone() {
            Ok(log) => {
                self.log = Some(file);
                Ok(log)
            }
            Err(source) => {
                let left = self.directory.discard_file(&[LOG_NAME], &[&file]);
                Err(fail(source, left))
            }
        }
    }

    /// Stores the settings that the cameras confirmed.
    ///
    /// Revision 0 is `effective-session.toml`. A later one is named
    /// `effective-session-0001.toml` and so on. If that name is taken, the
    /// revision rises to the next free one, at most 1023 further. A file with
    /// one of these names is always complete.
    pub fn save_settings(
        &mut self,
        revision: u32,
        effective_toml: &str,
    ) -> Result<SavedSettings, RunFileError> {
        if revision == 0 {
            let (path, staged) = self.save(SETTINGS_NAME, effective_toml)?;
            // A handle that was opened by the temporary name would keep that
            // name alive on a network file system. Without a handle the
            // settings count as a foreign file, which keeps the directory.
            self.settings = staged.into_published_file().map(|file| OwnFile {
                file,
                sha256: Some(Sha256::digest(effective_toml).into()),
            });
            return Ok(SavedSettings { revision, path });
        }
        let last = revision.saturating_add(MAX_REVISION_ATTEMPTS - 1);
        for revision in revision..=last {
            let name = revision_name(revision);
            match self.save(&name, effective_toml) {
                Ok((path, _)) => return Ok(SavedSettings { revision, path }),
                Err(error)
                    if error.source.kind() == io::ErrorKind::AlreadyExists
                        && error.retained.is_empty() => {}
                Err(error) => return Err(error),
            }
        }
        Err(RunFileError {
            path: self.directory.current_path().join(revision_name(revision)),
            source: io::Error::other("configuration revision reservations exhausted"),
            retained: Vec::new(),
        })
    }

    fn save(&self, name: &str, content: &str) -> Result<(PathBuf, Staged), RunFileError> {
        let fail = |source, leftovers| RunFileError {
            path: self.directory.current_path().join(name),
            source,
            retained: what_remains(leftovers),
        };
        match self.directory.is_taken(name) {
            Ok(false) => {}
            Ok(true) => return Err(fail(io::ErrorKind::AlreadyExists.into(), Vec::new())),
            Err(source) => return Err(fail(source, Vec::new())),
        }
        let temporary_name = format!("{name}.incomplete");
        let mut staged = Staged::create(&self.directory, temporary_name, name.to_owned())
            .map_err(|NotCreated { source, leftovers }| fail(source, leftovers))?;
        if let Err(source) = staged.write(content.as_bytes()) {
            return Err(fail(source, staged.discard()));
        }
        match staged.publish() {
            Ok(path) => Ok((path, staged)),
            // They are stored, and nothing says that another file has their name. That
            // the system does not tell more is no reason to remove them.
            Err(NotStored {
                step: PublishStep::Confirm,
                state:
                    FileState {
                        final_name: NameState::ThisFile | NameState::Unknown,
                        data: data @ (DataLocation::At(_) | DataLocation::Unknown),
                        ..
                    },
                source,
                ..
            }) => {
                let source = io::Error::other(format!("the settings are complete, but {source}"));
                Err(RunFileError {
                    retained: vec![match data {
                        DataLocation::At(path) => Retained::At(path),
                        DataLocation::Unknown | DataLocation::Lost => Retained::Unknown,
                    }],
                    ..fail(source, Vec::new())
                })
            }
            Err(error) => Err(fail(error.source, staged.discard())),
        }
    }

    /// Reserves the first free name of `stem`, `stem-001` to `stem-999` for a
    /// segment, before its Recording Trigger is accepted.
    ///
    /// A name is taken if the finished or the unfinished recording of an
    /// earlier reservation or any entry of the directory has it, also in other
    /// letter case. A request is refused if the run directory was deleted or
    /// became read-only, or if the name is too long for the file system. A full
    /// disk is only noticed when the file is created.
    ///
    /// This lists the directory, about 0.3 ms per 1000 files if
    /// they are cached, and can wait for the disk. Do it outside of code with
    /// a deadline.
    pub fn reserve(&mut self, stem: &str) -> Result<SegmentReservation, ReserveError> {
        self.names.reserve(&self.directory, stem)
    }

    /// Makes the names of a rejected Recording Trigger available again. Drops a
    /// reservation of another run, where its names stay taken.
    pub fn release(&mut self, reservation: SegmentReservation) {
        self.names.release(reservation);
    }

    /// Whether the files of the run are where [`path`](Self::path) leads to.
    pub fn check_location(&self) -> Result<(), MovedError> {
        if self.directory.is_at_its_path() {
            Ok(())
        } else {
            Err(MovedError {
                path: self.path().to_owned(),
                current: self.directory.location(),
            })
        }
    }

    /// Checks that the log and first settings still have their original names
    /// and contents. Call after closing the log, with the hash of its writes.
    /// Reads both files through the original handles and leaves everything in place.
    pub fn check_session_files(self, log_sha256: [u8; 32]) -> Result<(), KeptReason> {
        let log = OwnFile {
            file: self.log.ok_or(KeptReason::FileChanged(LOG_NAME))?,
            sha256: Some(log_sha256),
        };
        let settings = self
            .settings
            .ok_or(KeptReason::FileChanged(SETTINGS_NAME))?;
        check_unchanged(&self.directory, LOG_NAME, &log)?;
        check_unchanged(&self.directory, SETTINGS_NAME, &settings)?;
        if !self.directory.is_at_its_path() {
            return Err(KeptReason::Moved);
        }
        Ok(())
    }

    /// Removes the directory if the run left nothing worth keeping in it: no
    /// file at all, or only the log and the first settings, unchanged.
    ///
    /// The caller has to know that the log holds nothing of interest, closes it
    /// and passes the SHA-256 of everything written to it. Without a hash an
    /// existing log is kept.
    ///
    /// In doubt everything is kept, so a run in which the file of a segment was
    /// created always stays. An error means that some files were removed before
    /// something unexpected happened.
    pub fn remove_unused(mut self, log_sha256: Option<[u8; 32]>) -> Result<Removal, RemovalError> {
        if let Some(reason) = self.names.in_use() {
            return Ok(Removal::Kept(reason));
        }
        // The log goes last because it explains what happened.
        let settings = self.settings.map(|own| (SETTINGS_NAME, own));
        let log = self.log.map(|file| OwnFile {
            file,
            sha256: log_sha256,
        });
        let files: Vec<_> = settings
            .into_iter()
            .chain(log.map(|own| (LOG_NAME, own)))
            .collect();
        let checked = [&self.parent, &*self.directory]
            .into_iter()
            .try_for_each(|directory| Ok(directory.check_writable()?))
            .and_then(|()| check_unused(&self.directory, files));
        let files = match checked {
            Ok(files) => files,
            Err(reason) => return Ok(Removal::Kept(reason)),
        };
        let mut removed_any = false;
        let result = files
            .iter()
            .try_for_each(|(name, unchanged)| {
                self.directory.remove_closed_file(name, *unchanged)?;
                removed_any = true;
                Ok(())
            })
            .and_then(|()| {
                self.parent
                    .remove_directory(&self.directory)
                    .map_err(|leftover| KeptReason::Failed(leftover.source))
            });
        match result {
            Ok(()) => {
                // At worst a power failure brings the empty directory back.
                let _ = self.parent.sync();
                Ok(Removal::Removed)
            }
            Err(reason) if removed_any => Err(RemovalError {
                path: self.directory.current_path(),
                reason,
            }),
            Err(reason) => Ok(Removal::Kept(reason)),
        }
    }
}

fn run_name(start: UtcTime) -> String {
    let UtcTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
        microsecond,
        ..
    } = start;
    format!("record-{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}.{microsecond:06}Z")
}

fn revision_name(revision: u32) -> String {
    format!("effective-session-{revision:04}.toml")
}

/// Closes the files and returns how to recognize them if the directory holds
/// nothing else and nobody changed them.
fn check_unused(
    directory: &Directory,
    files: Vec<(&'static str, OwnFile)>,
) -> Result<Vec<(&'static str, Fingerprint)>, KeptReason> {
    if !directory.is_at_its_path() {
        return Err(KeptReason::Moved);
    }
    for name in directory.names()? {
        if !files.iter().any(|(own, _)| name == *own) {
            return Err(KeptReason::HoldsOtherFile(name));
        }
    }
    files
        .into_iter()
        .map(|(name, own)| Ok((name, check_unchanged(directory, name, &own)?)))
        .collect()
}

fn check_unchanged(
    directory: &Directory,
    name: &'static str,
    own: &OwnFile,
) -> Result<Fingerprint, KeptReason> {
    // Taken first, so that it does not cover a change after the comparison.
    let fingerprint = directory::fingerprint(&own.file)?;
    let unchanged = directory.state_of(name, &own.file) == NameState::ThisFile
        && directory::link_count(&own.file)? == 1
        && own.sha256 == Some(sha256(&own.file)?)
        && directory::fingerprint(&own.file)? == fingerprint;
    if unchanged {
        Ok(fingerprint)
    } else {
        Err(KeptReason::FileChanged(name))
    }
}

fn sha256(file: &File) -> io::Result<[u8; 32]> {
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    let mut position = 0;
    loop {
        match file.read_at(&mut buffer, position) {
            Ok(0) => return Ok(hash.finalize().into()),
            Ok(length) => {
                hash.update(&buffer[..length]);
                position += length as u64;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// The log or a settings file could not be created.
#[derive(Debug)]
pub struct RunFileError {
    pub path: PathBuf,
    pub source: io::Error,
    /// Files of the failed attempt that are still there: one that could not be
    /// removed again, or complete settings whose path is not known.
    pub retained: Vec<Retained>,
}

impl fmt::Display for RunFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot create {}: {}", self.path.display(), self.source)?;
        write_retained(f, &self.retained)
    }
}

impl Error for RunFileError {}

/// The files of the run are somewhere else than its path says.
#[derive(Debug)]
pub struct MovedError {
    pub path: PathBuf,
    /// Where they are, if the system knows.
    pub current: Option<PathBuf>,
}

impl fmt::Display for MovedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Run directory moved or replaced, or no longer accessible at {}. ",
            self.path.display()
        )?;
        if let Some(current) = &self.current {
            write!(f, "Its files are in {}. ", current.display())?;
        }
        f.write_str("Check the output location before using any files.")
    }
}

impl Error for MovedError {}

/// Some files of an unused run directory were removed and others not.
#[derive(Debug)]
pub struct RemovalError {
    pub path: PathBuf,
    pub reason: KeptReason,
}

impl fmt::Display for RemovalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Could not finish cleaning up {}: {}",
            self.path.display(),
            self.reason
        )
    }
}

impl Error for RemovalError {}

impl fmt::Display for KeptReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Recorded => f.write_str("a recording was started in it or failed to start"),
            Self::Reserved => f.write_str("the name of a recording is still reserved in it"),
            Self::HoldsOtherFile(name) => write!(f, "it also holds {}", name.display()),
            Self::FileChanged(name) => write!(f, "{name} is not known to be as the run wrote it"),
            Self::Moved => f.write_str("it was moved or replaced"),
            Self::Failed(error) => error.fmt(f),
        }
    }
}

impl From<io::Error> for KeptReason {
    fn from(error: io::Error) -> Self {
        Self::Failed(error)
    }
}
