use std::{error::Error, fmt};

use cam_recorder_config::{AppliedSession, RequestedSession};
use cam_recorder_events::DeviceNanos;
use cam_recorder_images::ImageLease;
use cam_recorder_timing::FrameRate;

use crate::text::MAX_ATTRIBUTE_BYTES;

/// The largest text that readers of recordings accept.
const MAX_TEXT_BYTES: usize = 4 << 20;

/// The image of one camera and what is known about its transfer.
///
/// All cameras of a group share one lease, so each of them holds a clone.
#[derive(Clone, Debug)]
pub struct CapturedImage {
    pub lease: ImageLease,
    /// When the frame grabber had the whole frame, by its own clock. `None` if
    /// it did not say.
    pub transferred_ns: Option<DeviceNanos>,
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
        let rate = FrameRate::from_hz(applied.settings().hardware.frame_rate_hz)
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
