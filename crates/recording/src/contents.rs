//! What a recording says about itself, whether or not it is right.

use crate::{json::Object, session_file, value::Attributes};
use cam_recorder_model::{Orientation, PixelFormat};
use std::collections::BTreeMap;

/// How many rows have each text.
pub type Counts = BTreeMap<String, u64>;

/// Everything but the images. A part that is missing or damaged is `None`, and
/// the findings say why.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Contents {
    pub layout: Attributes,
    pub recording: Attributes,
    pub configuration: Configuration,
    pub losses: Option<Vec<String>>,
    /// The entries that could be read.
    pub evidence: Option<Vec<Object>>,
    pub unreadable_evidence: u64,
    pub rejections: Rejections,
    pub trigger: Option<Trigger>,
    pub cameras: Vec<Camera>,
    /// The file has all cameras of its configuration and no others.
    pub camera_list_complete: bool,
}

/// How far the file got. This is separate from [`Contents::capture_complete`]
/// and [`Contents::valid`]: a published file can hold an invalid recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionState {
    /// Written and verified.
    Complete,
    Incomplete,
    VerificationFailed,
}

impl Contents {
    /// The readable entries and the others.
    pub fn evidence_count(&self) -> Option<u64> {
        let readable = self.evidence.as_ref()?.len() as u64;
        Some(readable + self.unreadable_evidence)
    }

    pub fn completion_state(&self) -> Option<CompletionState> {
        match self.recording.text("completion_state")? {
            "complete" => Some(CompletionState::Complete),
            "incomplete" => Some(CompletionState::Incomplete),
            "verification_failed" => Some(CompletionState::VerificationFailed),
            _ => None,
        }
    }

    /// The whole recording window was captured, with or without losses.
    pub fn capture_complete(&self) -> Option<bool> {
        self.recording.boolean("capture_complete")
    }

    /// No frame was lost and nothing else went wrong.
    pub fn valid(&self) -> Option<bool> {
        self.recording.boolean("valid")
    }

    /// Host monotonic time of the last image across all cameras. A valid,
    /// complete recording only supplies this evidence when every observation
    /// has a receipt time that agrees with its image timestamp.
    pub fn last_received_ns(&self) -> Option<u64> {
        let mut latest = None;
        for camera in &self.cameras {
            let received = camera.observations.last_received_ns?;
            latest = latest.max(Some(received));
        }
        latest
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Configuration {
    /// All but the two JSON texts.
    pub attributes: Attributes,
    /// The settings that the cameras confirmed.
    pub applied: StoredJson,
    /// They do not match their digest.
    pub(crate) applied_is_damaged: bool,
    /// The settings that the operator asked for.
    pub requested: StoredJson,
    /// `None` if the whole configuration is missing.
    pub has_effective_toml: Option<bool>,
    pub(crate) session_file: Option<Result<String, session_file::Problem>>,
}

impl Configuration {
    pub fn window(&self) -> Option<Window> {
        let frames = |name| self.attributes.integer(name);
        let window = Window {
            pre: u64::try_from(frames("pre_trigger_frames")?).ok()?,
            post: u64::try_from(frames("post_trigger_frames")?).ok()?,
        };
        (window.post > 0 && window.pre.checked_add(window.post).is_some()).then_some(window)
    }

    /// The configured frame rate in hertz.
    pub fn frame_rate(&self) -> Option<f64> {
        let rate = self.attributes.number("fps")?;
        (rate.is_finite() && rate > 0.0).then_some(rate)
    }
}

/// Frames before the trigger and from the trigger on, as the file has them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub pre: u64,
    pub post: u64,
}

impl Window {
    pub fn frames(self) -> u64 {
        self.pre + self.post
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum StoredJson {
    #[default]
    Missing,
    Unreadable,
    Object(Object),
}

impl StoredJson {
    pub fn object(&self) -> Option<&Object> {
        match self {
            Self::Object(object) => Some(object),
            Self::Missing | Self::Unreadable => None,
        }
    }
}

/// The accepted request that made the recording.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Trigger {
    pub attributes: Attributes,
    /// The last frame before the trigger, camera by camera.
    pub boundary_cameras: Option<Vec<String>>,
    pub boundary_frame_ids: Option<Vec<u64>>,
}

/// Requests that were refused while the recording was made.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rejections {
    pub count: Option<u64>,
    pub by_reason: Option<Counts>,
    pub by_source: Option<Counts>,
    pub omitted: Option<Omitted>,
}

/// Refused requests that did not fit into the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Omitted {
    pub count: u64,
    /// The limit that was reached, empty if nothing was omitted.
    pub limit: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Camera {
    /// The group in the file, such as `Camera_3`.
    pub group: String,
    /// The name in the configuration, or else the group.
    pub name: String,
    pub attributes: Attributes,
    pub hardware_id: Option<String>,
    /// `None` if it is unknown or not a multiple of 90 degrees.
    pub orientation: Option<Orientation>,
    pub(crate) stored_orientation: Option<serde_json::Value>,
    pub stored_images: Option<StoredImages>,
    /// One per image.
    pub frame_ids: Option<Vec<u64>>,
    /// Which counter the frame IDs come from.
    pub frame_id_source: Option<String>,
    pub settings: Option<Attributes>,
    pub timing: Option<Attributes>,
    pub accounting: Option<Attributes>,
    pub observations: Observations,
}

impl Camera {
    pub fn pixel_format(&self) -> Option<PixelFormat> {
        self.settings.as_ref()?.text("pixel_format")?.parse().ok()
    }
}

/// The dataset with the images as described in the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredImages {
    pub count: u64,
    pub height: u64,
    pub width: u64,
    pub sample_type: String,
    /// Uncompressed. `None` if this overflows.
    pub bytes: Option<u128>,
    pub chunks: Option<Vec<u64>>,
    pub compression: Option<Compression>,
    pub shuffled: bool,
    pub checksums: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compression {
    Gzip { level: Option<u32> },
    Lzf,
    Unknown,
}

/// The frames that the recorder waited for, including those without an image.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Observations {
    pub count: Option<u64>,
    pub by_status: Option<Counts>,
    pub(crate) sources: Option<Counts>,
    pub clock_sources: Option<Counts>,
    pub device_clock_sources: Option<Counts>,
    pub with_device_timestamp: Option<u64>,
    pub with_raw_ticks: Option<u64>,
    /// The known IDs of all frames in the order in which they arrived. Empty if
    /// the images have the same column or the IDs cannot be read.
    pub(crate) frame_ids: Vec<u64>,
    /// The ID of the last frame that was counted before the trigger.
    pub(crate) last_before_trigger: Option<u64>,
    /// Available only when all receipt times of this camera were verified.
    pub(crate) last_received_ns: Option<u64>,
}
