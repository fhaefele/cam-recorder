//! An open recording as it is shown.

use crate::{
    RecordingId,
    alignment::{Alignment, Cell, align},
    identity::{AlignmentKey, ContentKey},
    render::{self, Size},
    session_log::{self, Evidence},
    transfer_times::{self, Observed},
};
use cam_recorder_model::{Orientation, PixelFormat};
use cam_recorder_recording::{Camera, Contents, FileState, Playback, Recording, Samples, Timeline};
use std::{fmt, path::Path, sync::Arc};

/// An answer has one image of each camera.
pub(crate) const MAX_CAMERAS: usize = 8;
/// The images of all cameras at one position, as they are shown. A packet has
/// room for them even if they cannot be compressed. Four cameras with
/// 2448 x 2048 pixels need less than half of it.
const MAX_GROUP_BYTES: u64 = 128 << 20;
/// Coloured marks need this many. Stored samples have one or two.
const SHOWN_BYTES_PER_PIXEL: u64 = 3;

/// By what the images of several cameras are put side by side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    /// By the pulse that caused them, found from their transfer times.
    Timestamps,
    /// By their number in the recording. The same number can mean different
    /// pulses.
    Recorded,
}

impl Order {
    pub fn name(self) -> &'static str {
        match self {
            Self::Timestamps => "timestamps",
            Self::Recorded => "recorded",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        let all = [Self::Timestamps, Self::Recorded];
        all.into_iter().find(|order| order.name() == name)
    }
}

impl fmt::Display for Order {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The positions of a recording in one order.
#[derive(Debug)]
pub enum Positions {
    Timestamps(Alignment),
    Recorded(Timeline),
}

impl Positions {
    pub fn count(&self) -> u64 {
        match self {
            Self::Timestamps(alignment) => alignment.len(),
            Self::Recorded(timeline) => timeline.len(),
        }
    }

    /// The number of the first position relative to the trigger, which has 0, or
    /// `None` if it is not known where the trigger is.
    pub fn first_trigger_relative(&self) -> Option<i64> {
        match self {
            Self::Timestamps(alignment) => alignment.first_trigger_relative(),
            Self::Recorded(timeline) => Some(timeline.first_trigger_relative()),
        }
    }

    /// Nothing outside of the recording.
    pub fn cell(&self, camera: usize, position: u64) -> Option<Cell> {
        match self {
            Self::Timestamps(alignment) => alignment.cell(camera, position),
            Self::Recorded(timeline) => (position < timeline.len()).then(|| {
                let image = timeline.image(camera, position);
                image.map_or(Cell::Missing, Cell::Image)
            }),
        }
    }
}

/// What the browser has to know to show the images of a camera.
#[derive(Clone, Debug)]
pub struct ClipCamera {
    /// The hardware ID if the recording does not know its configuration.
    pub name: String,
    pub width: u64,
    pub height: u64,
    pub format: PixelFormat,
    /// How far the stored image is turned counter-clockwise. Turning it back
    /// shows it upright.
    pub orientation: Orientation,
}

/// A recording whose images can be shown.
#[derive(Clone)]
pub struct Clip {
    pub(crate) origin: (Arc<str>, RecordingId),
    recording: Arc<Recording>,
    content: ContentKey,
    /// The log of the session before it was read. It is not there if the
    /// recording was copied first.
    log: Option<FileState>,
    cameras: Vec<ClipCamera>,
    sizes: Vec<Size>,
    timestamps: Result<Arc<Positions>, String>,
    recorded: Result<Arc<Positions>, String>,
}

/// An open recording that is known to have images to show.
pub(crate) struct Checked {
    recording: Recording,
    observed: Observed,
    pub(crate) content: ContentKey,
}

impl Checked {
    pub(crate) fn file(&self) -> FileState {
        self.recording.file_state()
    }

    /// Refuses a recording if its images must not be shown.
    fn of(recording: Recording) -> Result<Self, String> {
        match recording.playback_including_unfinished() {
            Playback::Unpublished(problem) => Err((*problem).into()),
            Playback::Refused(problem) => Err(format!("the images are not certain: {problem}")),
            Playback::Ready(_) | Playback::PositionsUnknown(_) => {
                let cameras = cameras(recording.contents())?;
                render::check_memory(&sizes(&recording, &cameras))?;
                let observed = transfer_times::observed(&recording)?;
                let content = ContentKey::of(&recording, &observed);
                Ok(Self {
                    recording,
                    observed,
                    content,
                })
            }
        }
    }
}

/// Opens a recording and refuses it if its images must not be shown.
pub(crate) fn check(path: &Path) -> Result<Checked, String> {
    let recording = Recording::open(path);
    Checked::of(recording.map_err(|error| format!("cannot read recording: {error}"))?)
}

impl Clip {
    /// `path` is where the recording was found, because the log of its session
    /// lies beside it.
    pub(crate) fn new(
        checked: Checked,
        path: &Path,
        origin: (Arc<str>, RecordingId),
    ) -> Result<Self, String> {
        Self::with_evidence(checked, Evidence::Beside(path), origin)
    }

    pub(crate) fn published(
        path: &Path,
        expected: FileState,
        evidence: Evidence<'_>,
        origin: (Arc<str>, RecordingId),
    ) -> Result<Self, String> {
        let recording = Recording::open_no_link(path)
            .map_err(|error| format!("cannot read recording: {error}"))?;
        if recording.file_state() != expected {
            return Err("the published recording was changed or replaced".into());
        }
        if recording.contents().completion_state()
            != Some(cam_recorder_recording::CompletionState::Complete)
        {
            return Err("recording publication is not complete".into());
        }
        if let Playback::Unpublished(problem) = recording.playback() {
            return Err((*problem).into());
        }
        evidence.check_request(recording.contents())?;
        Self::with_evidence(Checked::of(recording)?, evidence, origin)
    }

    fn with_evidence(
        checked: Checked,
        evidence: Evidence<'_>,
        origin: (Arc<str>, RecordingId),
    ) -> Result<Self, String> {
        let Checked {
            recording,
            observed,
            content,
        } = checked;
        let cameras = cameras(recording.contents())?;
        let sizes = sizes(&recording, &cameras);
        let recorded = match recording.playback_including_unfinished() {
            Playback::Ready(timeline) => Ok(Arc::new(Positions::Recorded(timeline.clone()))),
            Playback::PositionsUnknown(problem) | Playback::Refused(problem) => {
                Err(problem.clone())
            }
            Playback::Unpublished(problem) => Err((*problem).into()),
        };
        let log = match evidence {
            Evidence::Beside(path) => session_log::state(path),
            Evidence::Captured(..) => None,
        };
        let timestamps = align_cameras(&recording, &observed, evidence);
        Ok(Self {
            origin,
            recording: Arc::new(recording),
            content,
            log,
            cameras,
            sizes,
            timestamps,
            recorded,
        })
    }

    /// Whether the log beside `path` can align the images although the earlier one
    /// could not.
    pub(crate) fn has_new_log(&self, path: &Path) -> bool {
        self.cameras.len() > 1 && self.timestamps.is_err() && session_log::state(path) != self.log
    }

    /// The same recording aligned with the log that is beside `path` now.
    pub(crate) fn with_new_log(&self, path: &Path) -> Result<Self, String> {
        let observed = transfer_times::observed(&self.recording)?;
        Ok(Self {
            // From before it is read, so that a change during it is noticed.
            log: session_log::state(path),
            timestamps: align_cameras(&self.recording, &observed, Evidence::Beside(path)),
            ..self.clone()
        })
    }

    pub fn cameras(&self) -> &[ClipCamera] {
        &self.cameras
    }

    pub fn contents(&self) -> &Contents {
        self.recording.contents()
    }

    pub(crate) fn sizes(&self) -> &[Size] {
        &self.sizes
    }

    /// What is damaged or contradicts itself in the file. This can concern single
    /// images, which are refused when they are read.
    pub fn problems(&self) -> Vec<String> {
        let warning = self
            .is_unfinished()
            .then(|| "This recording is unfinished and has not been published.".to_owned());
        let errors = self.recording.findings().errors();
        warning
            .into_iter()
            .chain(errors.map(ToString::to_string))
            .collect()
    }

    pub(crate) fn is_unfinished(&self) -> bool {
        matches!(self.recording.playback(), Playback::Unpublished(_))
    }

    /// The positions in an order, or why it is not available.
    pub fn positions(&self, order: Order) -> Result<&Positions, &str> {
        let positions = match order {
            Order::Timestamps => &self.timestamps,
            Order::Recorded => &self.recorded,
        };
        positions.as_deref().map_err(String::as_str)
    }

    /// What to show unless somebody asks for something else. Several cameras are
    /// never shown side by side without an alignment just like that.
    pub fn usual_order(&self) -> Option<Order> {
        let order = if self.cameras.len() < 2 {
            Order::Recorded
        } else {
            Order::Timestamps
        };
        self.positions(order).is_ok().then_some(order)
    }

    pub(crate) fn content(&self) -> ContentKey {
        self.content
    }

    /// Nothing if the images could not be aligned.
    pub(crate) fn alignment(&self) -> Option<AlignmentKey> {
        match self.positions(Order::Timestamps) {
            Ok(Positions::Timestamps(alignment)) => Some(AlignmentKey::of(alignment)),
            _ => None,
        }
    }

    pub(crate) fn file(&self) -> FileState {
        self.recording.file_state()
    }

    /// Whether nothing happened to the file since it was opened.
    pub(crate) fn is_untouched(&self) -> bool {
        self.recording.is_untouched()
    }

    /// The same recording after something happened to its file, or nothing if this
    /// may have been more than another name or the deletion.
    pub(crate) fn again(&self) -> Option<Self> {
        self.recheck(self.recording.open_again().ok())
    }

    fn recheck(&self, first: Option<Recording>) -> Option<Self> {
        // A chmod just after a rename can interrupt the first read. This
        // handle may be the only way left to reach the recording.
        let check = |recording| Checked::of(recording).ok();
        let checked = first
            .and_then(check)
            .or_else(|| self.recording.open_again().ok().and_then(check))?;
        let is_same = checked.content == self.content
            && (checked.file() == self.file() || checked.file().seems_renamed_from(&self.file()));
        is_same.then(|| Self {
            sizes: sizes(&checked.recording, &self.cameras),
            recording: Arc::new(checked.recording),
            ..self.clone()
        })
    }

    /// Fails rather than return samples of another file or damaged ones.
    pub(crate) fn read_image(&self, camera: usize, image: u64) -> Result<Samples, String> {
        let samples = self.recording.read_image(camera, image);
        // The reader accepts a deletion, which can hide that the samples are new.
        if !self.is_untouched() {
            return Err("the file changed while the image was read".into());
        }
        samples.map_err(|error| error.to_string())
    }
}

fn align_cameras(
    recording: &Recording,
    observed: &Observed,
    evidence: Evidence<'_>,
) -> Result<Arc<Positions>, String> {
    if recording.contents().cameras.len() < 2 {
        return Err("one camera needs no alignment".into());
    }
    let cameras = transfer_times::comparable(recording, observed, evidence)?;
    let rate = recording.contents().configuration.frame_rate();
    let rate = rate.ok_or("the frame rate is unknown")?;
    let alignment = align(rate, &cameras).map_err(|error| error.to_string())?;
    Ok(Arc::new(Positions::Timestamps(alignment)))
}

fn sizes(recording: &Recording, cameras: &[ClipCamera]) -> Vec<Size> {
    let cameras = cameras.iter().enumerate();
    cameras
        .map(|(index, camera)| Size {
            pixels: camera.width * camera.height,
            bytes_per_sample: camera.format.bytes_per_sample() as u64,
            // Images that cannot be read are not decoded either.
            chunk_bytes: recording.chunk_bytes(index).unwrap_or(0),
        })
        .collect()
}

fn cameras(contents: &Contents) -> Result<Vec<ClipCamera>, String> {
    if contents.cameras.is_empty() || contents.cameras.len() > MAX_CAMERAS {
        let count = contents.cameras.len();
        return Err(format!("recordings of {count} cameras cannot be shown"));
    }
    let mut bytes = contents.cameras.iter().map(|camera| {
        let images = camera.stored_images.as_ref()?;
        let pixels = images.width.checked_mul(images.height)?;
        pixels.checked_mul(SHOWN_BYTES_PER_PIXEL)
    });
    let total = bytes.try_fold(0_u64, |total, bytes| total.checked_add(bytes?));
    if total.is_none_or(|total| total > MAX_GROUP_BYTES) {
        let megapixels = |bytes: u64| (bytes / SHOWN_BYTES_PER_PIXEL) as f64 / 1e6;
        return Err(format!(
            "one image of every camera has {:.1} megapixels together, and no more than {:.1} can be shown",
            total.map_or(f64::INFINITY, megapixels),
            megapixels(MAX_GROUP_BYTES),
        ));
    }
    contents.cameras.iter().map(camera).collect()
}

fn camera(camera: &Camera) -> Result<ClipCamera, String> {
    let unknown = |what: &str| format!("{}: the {what} is unknown", camera.name);
    let images = camera.stored_images.as_ref();
    let images = images.ok_or_else(|| unknown("image size"))?;
    let hardware_id = camera.hardware_id.as_ref();
    let is_configured = camera.name != camera.group;
    Ok(ClipCamera {
        name: hardware_id
            .filter(|_| !is_configured)
            .unwrap_or(&camera.name)
            .clone(),
        width: images.width,
        height: images.height,
        format: camera
            .pixel_format()
            .ok_or_else(|| unknown("pixel format"))?,
        orientation: camera.orientation.ok_or_else(|| unknown("orientation"))?,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    fn open(path: &Path) -> Clip {
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../recording/tests/data");
        fs::copy(data.join("valid.h5"), path).unwrap();
        Clip::new(check(path).unwrap(), path, ("test".into(), RecordingId(1))).unwrap()
    }

    #[test]
    fn a_permission_change_during_reopening_keeps_the_renamed_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a.h5");
        let clip = open(&path);
        let moved = directory.path().join("b.h5");
        fs::rename(&path, &moved).unwrap();
        let interrupted = clip.recording.open_again().unwrap();
        let mut permissions = fs::metadata(&moved).unwrap().permissions();
        permissions.set_readonly(true);
        let start = std::time::Instant::now();
        while interrupted.is_untouched() {
            assert!(start.elapsed().as_secs() < 5);
            fs::set_permissions(&moved, permissions.clone()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let reopened = clip.recheck(Some(interrupted));
        assert!(reopened.unwrap().read_image(0, 0).is_ok());
    }

    /// The deletion is the last change of the file and hides the one before.
    #[test]
    fn an_image_is_refused_if_its_file_changes_just_before_it_is_read() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a.h5");
        let clip = open(&path);
        assert!(clip.read_image(0, 0).is_ok());

        std::thread::sleep(std::time::Duration::from_millis(30));
        let (time, bytes) = {
            let file = fs::metadata(&path).unwrap();
            (file.modified().unwrap(), file.len())
        };
        fs::write(&path, vec![0; bytes as usize]).unwrap();
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(time).unwrap();
        fs::remove_file(&path).unwrap();
        let error = clip.read_image(0, 0).unwrap_err();
        assert!(error.contains("changed"), "{error}");
        assert!(clip.again().is_none());
    }
}
