use std::{
    any::Any,
    fmt,
    num::NonZeroUsize,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    time::Instant,
};

use cam_recorder_events::{
    EventBody, SegmentIncomplete, SegmentRef, Validity, WriterComplete, WriterFailure,
};
use cam_recorder_output::{SegmentFile, SegmentReservation};
use cam_recorder_recording::CompletionState;
use cam_recorder_segments::Segment;

use crate::{
    CapturedImage, Failure, SessionRecord,
    content::Content,
    probe::{Probe, Production, Step},
    verify::verify,
    write,
};

/// Threads that compress and later verify the images of one segment. More of
/// them take time away from the threads that receive images.
pub(crate) const THREADS: NonZeroUsize = NonZeroUsize::new(8).unwrap();

/// What became of a segment.
#[derive(Clone, Debug, PartialEq)]
pub enum Publication {
    /// The recording is verified and has its final name. It may be invalid.
    Complete(WriterComplete),
    /// The capture ended early. What there was is verified and keeps its
    /// temporary name.
    Incomplete(SegmentIncomplete),
    /// There is no finished recording. The error says where the rest is.
    Failed(WriterFailure),
}

impl Publication {
    pub fn segment(&self) -> &SegmentRef {
        match self {
            Self::Complete(event) => &event.segment,
            Self::Incomplete(event) => &event.segment,
            Self::Failed(event) => &event.segment,
        }
    }
}

impl From<Publication> for EventBody {
    fn from(publication: Publication) -> Self {
        match publication {
            Publication::Complete(event) => Self::WriterComplete(event),
            Publication::Incomplete(event) => Self::SegmentIncomplete(event),
            Publication::Failed(event) => Self::WriterFailure(event),
        }
    }
}

/// Writes a segment, verifies the file against the images in memory and
/// publishes it.
///
/// The images are released on return, when they are stored or cannot be. This
/// waits for the disk and does not panic.
///
/// A file gets its final name only after two verifications: one of what was
/// written, and one after it was marked as complete. After a failure the file
/// keeps its temporary name and says `verification_failed` if that can still be
/// written. Existing files are never touched.
pub fn store(
    reservation: SegmentReservation,
    segment: Segment<CapturedImage>,
    session: &SessionRecord,
) -> Publication {
    store_with(reservation, segment, session, &Production)
}

pub(crate) fn store_with(
    reservation: SegmentReservation,
    segment: Segment<CapturedImage>,
    session: &SessionRecord,
    probe: &dyn Probe,
) -> Publication {
    let identity = segment.identity.clone();
    // The segment is dropped inside, also by a panic.
    contained(move || try_store(reservation, &segment, session, probe)).unwrap_or_else(|error| {
        Publication::Failed(WriterFailure {
            segment: identity,
            error: error.to_string(),
        })
    })
}

fn try_store(
    reservation: SegmentReservation,
    segment: &Segment<CapturedImage>,
    session: &SessionRecord,
    probe: &dyn Probe,
) -> Result<Publication, Failure> {
    let started = Instant::now();
    let path = reservation.path();
    let file_name = path.file_name().unwrap_or_default().to_string_lossy();
    let content = Content::new(segment, session, &file_name)?;
    let file = reservation.create()?;
    if let Err(error) = contained(|| prepare(file.library_path(), &content, probe)) {
        return Err(abandon(file, &error));
    }
    let stored = if content.is_complete() {
        file.publish()
    } else {
        file.keep_incomplete()
    };
    let path = match stored {
        Ok(path) => path.to_string_lossy().into_owned(),
        Err(error) => {
            let problem = error.to_string();
            if content.is_complete()
                && let Some(file) = error.into_unpublished()
            {
                mark_failed(&file);
            }
            return Err(problem.into());
        }
    };
    // The recording is stored, so nothing can change the outcome any more.
    let _ = probe.reached(Step::Stored);
    let segment_ref = segment.identity.clone();
    let cameras = || content.cameras.iter();
    let id = |camera: &crate::content::CameraContent| camera.frames.camera_id.clone();
    Ok(if content.is_complete() {
        let mut losses = content.losses.texts.iter();
        Publication::Complete(WriterComplete {
            segment: segment_ref,
            path,
            validity: match losses.next() {
                None => Validity::Valid,
                Some(cause) => Validity::Invalid {
                    cause: cause.clone(),
                },
            },
            uncompressed_bytes: content.uncompressed_bytes(),
            write_duration_seconds: started.elapsed(),
        })
    } else {
        Publication::Incomplete(SegmentIncomplete {
            segment: segment_ref,
            path,
            failure_cause: content.failure_cause.clone().into_owned(),
            frame_counts: cameras()
                .map(|camera| (id(camera), camera.stored_frames().count() as u64))
                .collect(),
            camera_timing: cameras()
                .map(|camera| (id(camera), camera.timing.clone()))
                .collect(),
        })
    })
}

/// Makes the file ready for its final name, or for good if the capture ended
/// early.
fn prepare(path: &Path, content: &Content, probe: &dyn Probe) -> Result<(), Failure> {
    probe.reached(Step::Created)?;
    write::write(path, content, THREADS, probe)?;
    verify(path, content, CompletionState::Incomplete, THREADS)?;
    probe.reached(Step::Verified)?;
    if content.is_complete() {
        write::mark(path, write::CompletionState::Complete)?;
        probe.reached(Step::MarkedComplete)?;
        verify(path, content, CompletionState::Complete, THREADS)?;
    }
    Ok(probe.reached(Step::ReadyToPublish)?)
}

/// Keeps what was written under its temporary name.
fn abandon(file: SegmentFile, error: &Failure) -> Failure {
    let path = file.path();
    mark_failed(&file);
    let rest = match file.keep_incomplete() {
        Ok(path) => format!("What was written is in {}", path.display()),
        Err(error) => error.to_string(),
    };
    format!(
        "cannot store the recording {}: {error}. {rest}",
        path.display()
    )
    .into()
}

/// The file may be too damaged for that, and its name says enough.
fn mark_failed(file: &SegmentFile) {
    let state = write::CompletionState::VerificationFailed;
    let _ = contained(|| write::mark(file.library_path(), state));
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
