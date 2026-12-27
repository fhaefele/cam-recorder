use std::{error::Error, fmt};

use cam_recorder_config::{AppliedSession, RequestedSession};
use cam_recorder_images::{CameraImage, ImageShape};
use cam_recorder_recording::{
    layout::{MAX_CHUNKS, MAX_GROUP_BYTES, MAX_ID_CHARACTERS, MAX_IMAGE_BYTES},
    stored_text::MAX_ATTRIBUTE_BYTES,
};
use cam_recorder_timing::FrameRate;

use crate::write::CHUNK_ROWS;

/// The largest text that readers of recordings accept.
const MAX_TEXT_BYTES: usize = 4 << 20;

/// What a segment keeps of a frame that has an image.
#[derive(Clone, Debug)]
pub struct CapturedImage {
    pub image: CameraImage,
    /// From the start of waiting for the frame until it was received.
    pub acquisition_latency_ns: u64,
}

/// The settings with which segments are captured, as their recordings store
/// them.
///
/// Make it before the capture starts. Settings that no recording can hold are
/// then refused while nothing is lost.
#[derive(Clone, Debug)]
pub struct SessionRecord {
    pub(crate) revision: u64,
    pub(crate) requested: RequestedSession,
    pub(crate) applied: AppliedSession,
    pub(crate) rate: FrameRate,
}

impl SessionRecord {
    /// `revision` counts the changes of the settings within the session.
    pub fn new(
        revision: u64,
        requested: RequestedSession,
        applied: AppliedSession,
    ) -> Result<Self, UnstorableSession> {
        for (what, text, limit) in [
            (
                "requested settings",
                requested.canonical_json(),
                MAX_ATTRIBUTE_BYTES,
            ),
            (
                "applied settings",
                applied.canonical_json(),
                MAX_ATTRIBUTE_BYTES,
            ),
            (
                "effective session file",
                applied.effective_toml(),
                MAX_TEXT_BYTES,
            ),
        ] {
            if text.len() > limit {
                return Err(UnstorableSession(format!(
                    "the {what} take {} bytes, but a recording can only hold {limit}",
                    text.len()
                )));
            }
        }
        if i64::try_from(revision).is_err() {
            let problem = format!("the revision {revision} of the settings is too large");
            return Err(UnstorableSession(problem));
        }
        let settings = applied.settings();
        if let Some(error) = settings.timing_errors().first() {
            return Err(UnstorableSession(error.to_string()));
        }
        let (mut group_bytes, mut group_chunks) = (0, 0);
        for (camera, declared) in &settings.cameras {
            // It would end there for everybody who reads it.
            if declared.hardware_id.contains('\0') {
                return Err(UnstorableSession(format!(
                    "the hardware identity of {camera} contains a zero character, which a \
                     recording cannot hold"
                )));
            }
            let characters = declared.hardware_id.chars().count();
            if characters > MAX_ID_CHARACTERS {
                return Err(UnstorableSession(format!(
                    "the hardware identity of {camera} has {characters} characters, but a \
                     recording can only hold {MAX_ID_CHARACTERS}"
                )));
            }
            let region = declared.settings.readout_region;
            let shape = ImageShape::new(region, settings.pixel_format)
                .map_err(|error| UnstorableSession(format!("{camera}: {error}")))?;
            let bytes = shape.bytes() as u64;
            if bytes > MAX_IMAGE_BYTES {
                return Err(UnstorableSession(format!(
                    "an image of {camera} takes {bytes} bytes, but a recording can only hold \
                     {MAX_IMAGE_BYTES}"
                )));
            }
            group_bytes += bytes;
            group_chunks += shape.height().div_ceil(CHUNK_ROWS) as u64;
        }
        if group_bytes > MAX_GROUP_BYTES {
            return Err(UnstorableSession(format!(
                "one image of every camera takes {group_bytes} bytes together, but a recording \
                 can only hold {MAX_GROUP_BYTES}"
            )));
        }
        let groups = u64::from(settings.recording.window.total_frames());
        let chunks = groups * group_chunks;
        if chunks > MAX_CHUNKS {
            return Err(UnstorableSession(format!(
                "the images of a recording are stored in {chunks} parts of up to {CHUNK_ROWS} \
                 rows, but it can only hold {MAX_CHUNKS}"
            )));
        }
        let rate = FrameRate::from_hz(settings.hardware.frame_rate_hz)
            .map_err(|error| UnstorableSession(error.to_string()))?;
        Ok(Self {
            revision,
            requested,
            applied,
            rate,
        })
    }
}

/// Settings that cannot be stored in a recording.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnstorableSession(String);

impl fmt::Display for UnstorableSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for UnstorableSession {}
