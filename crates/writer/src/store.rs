use std::{
    any::Any,
    fmt,
    fs::{self, File},
    io::{self, Write as _},
    num::NonZeroUsize,
    ops::Range,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use cam_recorder_events::{
    EventBody, SegmentIncomplete, SegmentRef, StoreTiming, Validity, WriterComplete, WriterFailure,
};
use cam_recorder_output::{
    NamedSegment, Published as LinkState, SegmentFile, SegmentReservation, SyncedSegment,
};
use cam_recorder_recording::{
    CompletionState,
    stored_text::{MAX_ATTRIBUTE_BYTES, storable_cause},
};
use cam_recorder_segments::{Clearance, Segment, SegmentOutcome};

use crate::{
    CapturedImage, Failure, SessionRecord,
    content::{CameraContent, Content},
    probe::{Probe, Production, Step},
    verify::verify,
    write,
};

/// What became of a segment.
#[derive(Clone, Debug, PartialEq)]
pub enum Publication {
    /// The recording is verified and has its final name. It may be invalid.
    Complete(WriterComplete),
    /// The capture ended early. What there was is verified and keeps its
    /// temporary name.
    Incomplete(SegmentIncomplete),
    /// The recorder cannot vouch for a finished recording. The error says what
    /// there is and where. The link state says whether someone could already
    /// have seen the recording under its final name.
    Failed(WriterFailure, LinkState),
}

impl Publication {
    pub fn segment(&self) -> &SegmentRef {
        match self {
            Self::Complete(event) => &event.segment,
            Self::Incomplete(event) => &event.segment,
            Self::Failed(event, _) => &event.segment,
        }
    }
}

impl From<Publication> for EventBody {
    fn from(publication: Publication) -> Self {
        match publication {
            Publication::Complete(event) => Self::WriterComplete(event),
            Publication::Incomplete(event) => Self::SegmentIncomplete(event),
            Publication::Failed(event, _) => Self::WriterFailure(event),
        }
    }
}

/// Writes a segment and compares the file with the images in memory.
///
/// `reservation` must be the one whose path identifies the segment, otherwise
/// no file is created. `outcome` is the one that the segment was handed over
/// with. This takes long
/// and waits for the disk, so call it on a thread of its own. It does not panic.
/// The images are compressed and compared by `threads` more threads, see the
/// [documentation of the crate](crate#threads-and-memory).
///
/// After a failure the file keeps its temporary name. It has what was written
/// until then and says `verification_failed`. If there is no room for that, it
/// says `incomplete`, and the error tells why. The images are released, so the
/// slot of the segment can be abandoned.
pub fn write_segment(
    reservation: SegmentReservation,
    segment: Segment<CapturedImage>,
    outcome: SegmentOutcome,
    session: Arc<SessionRecord>,
    threads: NonZeroUsize,
) -> Result<Written, WriterFailure> {
    let probe = Arc::new(Production);
    write_segment_with(reservation, segment, outcome, session, threads, probe)
}

pub(crate) fn write_segment_with(
    reservation: SegmentReservation,
    segment: Segment<CapturedImage>,
    outcome: SegmentOutcome,
    session: Arc<SessionRecord>,
    threads: NonZeroUsize,
    probe: Arc<dyn Probe>,
) -> Result<Written, WriterFailure> {
    let started = Instant::now();
    let identity = segment.identity.clone();
    let create = move || {
        let path = reservation.path();
        if path.to_string_lossy() != segment.identity.event_id.as_str() {
            return Err(format!("{} is reserved for another recording", path.display()).into());
        }
        let file_name = path.file_name().unwrap_or_default().to_string_lossy();
        let content = Content::new(&segment, &outcome, &session, &file_name)?;
        let report = report(&content);
        let file = reservation.create()?;
        let mut images = 0..0;
        let written = contained(|| {
            probe.reached(Step::Created)?;
            let (spare, no_spare) = match spare_room(&file) {
                Ok(spare) => (Some(spare), None),
                Err(error) => (None, Some(error)),
            };
            let path = file.library_path();
            let written = write::write(path, &content, threads, &*probe, &mut images, spare);
            written.map_err(|error| match no_spare {
                None => error,
                // This matters only if the disk is full, and then it is the
                // reason why less can be recovered.
                Some(reason) => {
                    format!("{error}. No room was reserved for its end: {reason}").into()
                }
            })
        });
        let (file, timing) = match written {
            Ok(first) => check(file, &images, &content, threads, &*probe, Some(first))?,
            Err(error) => return Err(mark_failed(file, &images, &error)),
        };
        Ok(Written {
            timing,
            file_name: file_name.into_owned(),
            file,
            images,
            report,
            segment,
            outcome,
            session,
            threads,
            work: started.elapsed(),
            probe,
        })
    };
    contained(create).map_err(|error| failure(identity, &error))
}

/// A recording that was compared with its segment and is safe on the disk, but
/// has only its temporary name.
///
/// It keeps the images of the segment. Dropping it leaves the file as it is.
#[must_use = "the recording is not published"]
pub struct Written {
    timing: Option<StoreTiming>,
    file: SyncedSegment,
    /// Where the file has nothing but images.
    images: Range<u64>,
    file_name: String,
    segment: Segment<CapturedImage>,
    outcome: SegmentOutcome,
    session: Arc<SessionRecord>,
    threads: NonZeroUsize,
    /// Lacks the path and the duration.
    report: Publication,
    /// How long the recorder has worked on it.
    work: Duration,
    probe: Arc<dyn Probe>,
}

impl Written {
    /// Initial storage of a full window, before any later change of outcome.
    /// A partial capture has no second verification pass.
    pub fn initial_timing(&self) -> Option<StoreTiming> {
        self.timing
    }

    /// What the file says about the segment. A [`Clearance`] has to be for it.
    pub fn outcome(&self) -> &SegmentOutcome {
        &self.outcome
    }

    /// Stores another outcome, because something has spoken against the segment
    /// in the meantime. The file is compared with the segment again, which takes
    /// about as long as before. Otherwise this behaves like [`write_segment`].
    pub fn rewrite(self, outcome: SegmentOutcome) -> Result<Self, WriterFailure> {
        let started = Instant::now();
        let identity = self.segment.identity.clone();
        let change = move || {
            let file = self.file.into_file();
            let replaced = contained(|| {
                let content =
                    Content::new(&self.segment, &outcome, &self.session, &self.file_name)?;
                let path = file.library_path();
                write::replace_outcome(path, &self.images, &content, &*self.probe)?;
                Ok((report(&content), content))
            });
            let (report, file) = match replaced {
                Ok((report, content)) => {
                    let (images, threads) = (&self.images, self.threads);
                    let (file, _) = check(file, images, &content, threads, &*self.probe, None)?;
                    (report, file)
                }
                Err(error) => return Err(mark_failed(file, &self.images, &error)),
            };
            Ok(Self {
                file,
                report,
                outcome,
                work: self.work + started.elapsed(),
                ..self
            })
        };
        contained(change).map_err(|error| failure(identity, &error))
    }

    /// Gives the recording its final name and releases the images, so the slot
    /// of the segment is free afterwards.
    ///
    /// This does not wait for data. Call it directly after the selector gave the
    /// clearance, before it learns anything else. A recording that `clearance`
    /// is not for gets no final name.
    ///
    /// The recording of a capture that ended early keeps its temporary name.
    pub fn publish(self, clearance: &Clearance) -> Published {
        let is_meant = *clearance.handoff_id() == self.segment.handoff_id()
            && *clearance.outcome() == self.outcome;
        let _ = self.probe.reached(Step::Cleared);
        let file = match self.report {
            _ if !is_meant => LastStep::Refuse(self.file, self.images),
            Publication::Complete(_) => LastStep::Publish(self.file.give_final_name()),
            _ => LastStep::Keep(self.file),
        };
        let _ = self.probe.reached(Step::Named);
        Published {
            file,
            report: self.report,
            work: self.work,
            probe: self.probe,
        }
    }
}

/// A recording that has its last name unless that failed.
#[must_use = "only `finish` tells what became of the recording"]
pub struct Published {
    file: LastStep,
    report: Publication,
    work: Duration,
    probe: Arc<dyn Probe>,
}

enum LastStep {
    Publish(NamedSegment),
    Keep(SyncedSegment),
    /// With the place of its images.
    Refuse(SyncedSegment, Range<u64>),
}

/// The path and identity of the same completed recording at publication.
/// A later reader must check the file it opened against this snapshot.
#[derive(Debug)]
pub struct PublishedFile {
    pub path: PathBuf,
    pub metadata: fs::Metadata,
}

impl Published {
    /// Waits until the name is safe on the disk and tells what became of the
    /// segment. This can be done on any thread and needs no images.
    ///
    /// It can still return [`Publication::Failed`], although the slot was released
    /// long ago. The error says where the file is.
    pub fn finish(self) -> Publication {
        self.finish_with_metadata().0
    }

    /// Also returns the writer's file identity when available. A failure to
    /// obtain it can prevent playback but never changes the publication.
    pub fn finish_with_metadata(self) -> (Publication, Option<PublishedFile>) {
        let started = Instant::now();
        let stored = match self.file {
            LastStep::Publish(file) => file.finish_with_metadata(),
            LastStep::Keep(file) => file.into_file().keep_incomplete().map(|path| (path, None)),
            LastStep::Refuse(file, images) => {
                let problem = "the permission to publish was for something else";
                let error = mark_failed(file.into_file(), &images, &problem.into());
                let identity = self.report.segment().clone();
                return (
                    Publication::Failed(failure(identity, &error), LinkState::No),
                    None,
                );
            }
        };
        let (path, metadata) = match stored {
            Ok(stored) => stored,
            Err(error) => {
                let identity = self.report.segment().clone();
                return (
                    Publication::Failed(failure(identity, &error), error.state.published),
                    None,
                );
            }
        };
        let _ = self.probe.reached(Step::Stored);
        let stored_path = path.to_string_lossy().into_owned();
        let mut report = self.report;
        match &mut report {
            Publication::Complete(WriterComplete {
                path,
                write_duration_seconds,
                ..
            }) => {
                *path = stored_path;
                *write_duration_seconds = self.work + started.elapsed();
            }
            Publication::Incomplete(SegmentIncomplete { path, .. }) => *path = stored_path,
            Publication::Failed(..) => {}
        }
        (
            report,
            metadata.map(|metadata| PublishedFile { path, metadata }),
        )
    }
}

fn failure(segment: SegmentRef, error: &dyn fmt::Display) -> WriterFailure {
    WriterFailure {
        segment,
        error: error.to_string(),
    }
}

/// What will be reported about a recording, without its path and duration.
fn report(content: &Content) -> Publication {
    let segment = content.segment.identity.clone();
    let id = |camera: &CameraContent| camera.frames.camera_id.clone();
    let cameras = content.cameras.iter();
    if let SegmentOutcome::Incomplete { cause, .. } = content.outcome {
        let counts = cameras.clone();
        let counts = counts.map(|camera| (id(camera), camera.stored_frames().count() as u64));
        return Publication::Incomplete(SegmentIncomplete {
            segment,
            path: String::new(),
            // The file may have only the beginning of it.
            failure_cause: storable_cause(cause, MAX_ATTRIBUTE_BYTES).into_owned(),
            frame_counts: counts.collect(),
            camera_timing: cameras
                .map(|camera| (id(camera), camera.timing.clone()))
                .collect(),
        });
    }
    // The first loss is the cause that the operator sees.
    let validity = match content.losses.texts.first() {
        None => Validity::Valid,
        Some(cause) => Validity::Invalid {
            cause: cause.clone(),
        },
    };
    Publication::Complete(WriterComplete {
        segment,
        path: String::new(),
        validity,
        uncompressed_bytes: content.uncompressed_bytes(),
        timing: None,
        write_duration_seconds: Duration::ZERO,
    })
}

/// Compares a file with the segment and makes it ready for its last name.
fn check(
    file: SegmentFile,
    images: &Range<u64>,
    content: &Content,
    threads: NonZeroUsize,
    probe: &dyn Probe,
    initial: Option<write::ImageTiming>,
) -> Result<(SyncedSegment, Option<StoreTiming>), Failure> {
    let path = file.library_path();
    let checked = contained(|| {
        let before = verify(path, content, CompletionState::Incomplete, threads)?;
        probe.reached(Step::Verified)?;
        let after = if content.is_complete() {
            write::mark(path, images, write::CompletionState::Complete, probe)?;
            probe.reached(Step::MarkedComplete)?;
            Some(verify(path, content, CompletionState::Complete, threads)?)
        } else {
            None
        };
        probe.reached(Step::ReadyToSync)?;
        Ok((before, after))
    });
    let (before, after) = match checked {
        Ok(passes) => passes,
        Err(error) => return Err(mark_failed(file, images, &error)),
    };
    let started = Instant::now();
    let file = file.sync().map_err(|error| {
        let problem = Failure::from(format!("cannot sync it: {}", error.source));
        match error.into_unpublished() {
            Some(file) => mark_failed(file, images, &problem),
            None => problem,
        }
    })?;
    let sync_ns = started.elapsed().as_nanos() as u64;
    let timing = initial.zip(after).map(|(images, after)| StoreTiming {
        image_stage_ns: images.stage_ns,
        compression_work_ns: images.compression_ns,
        compression_helpers: images.helpers,
        chunk_write_ns: images.write_ns,
        verify_incomplete_ns: before.elapsed_ns,
        verify_incomplete_helpers: before.helpers,
        verify_complete_ns: after.elapsed_ns,
        verify_complete_helpers: after.helpers,
        sync_ns,
    });
    Ok((file, timing))
}

/// A file without a name on the disk of the recording, which takes the room that
/// the end of a recording needs if the disk is full until then.
fn spare_room(file: &SegmentFile) -> io::Result<File> {
    /// The index of the images since it was written last takes less than half.
    const BYTES: usize = 64 << 10;
    // Its directory can have been moved since it was opened.
    let path = fs::read_link(file.library_path())?;
    let mut spare = tempfile::tempfile_in(path.parent().unwrap_or(&path))?;
    spare.write_all(&vec![0; BYTES])?;
    Ok(spare)
}

/// Makes a file say that it is not good, and keeps it under its temporary name.
fn mark_failed(file: SegmentFile, images: &Range<u64>, error: &Failure) -> Failure {
    let mark = |state| {
        let path = file.library_path();
        contained(|| write::mark(path, images, state, &Production))
    };
    let unmarked = match mark(write::CompletionState::VerificationFailed) {
        Ok(()) => String::new(),
        Err(problem) => {
            // It must not say `complete` either. This word is shorter.
            let _ = mark(write::CompletionState::Incomplete);
            format!(". It could not be marked as failed: {problem}")
        }
    };
    let path = file.path();
    let rest = match file.keep_incomplete() {
        Ok(path) => format!("What was written is in {}", path.display()),
        Err(error) => error.to_string(),
    };
    let path = path.display();
    format!("cannot store the recording {path}: {error}. {rest}{unmarked}").into()
}

/// Turns a panic into a failure, so that it only costs one recording.
fn contained<T>(work: impl FnOnce() -> Result<T, Failure>) -> Result<T, Failure> {
    // What `work` has changed is either dropped or a file, which is verified
    // before anybody relies on it.
    catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|panic| Err(Panicked::from(panic).into()))
}

#[derive(Debug)]
struct Panicked(String);

impl From<Box<dyn Any + Send>> for Panicked {
    fn from(panic: Box<dyn Any + Send>) -> Self {
        Self(match panic.downcast::<String>() {
            Ok(message) => *message,
            Err(panic) => match panic.downcast::<&str>() {
                Ok(message) => (*message).into(),
                Err(_) => "unknown reason".into(),
            },
        })
    }
}

impl fmt::Display for Panicked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the writer panicked: {}", self.0)
    }
}

impl std::error::Error for Panicked {}
