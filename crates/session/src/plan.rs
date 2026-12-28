//! What a session needs to know before the pulses start.

use std::{collections::BTreeMap, num::NonZeroUsize, sync::Arc, time::Duration};

use cam_recorder_camera_protocol::{CameraError, OpenRefusal, OpenRequest, Opened, driver_buffers};
use cam_recorder_config::{AppliedSession, RequestedSession, Settings};
use cam_recorder_events::{AcknowledgementRoute, Startup};
use cam_recorder_images::ImageShape;
use cam_recorder_model::{CameraName, RunId};
use cam_recorder_timing::{
    CameraTiming, FrameRate, InvalidTiming, PulseRole, PulseRun, capture_deadline,
};
use cam_recorder_writer::{SessionRecord, UnstorableSession};

/// One revision of the settings.
///
/// Everything that depends on the settings of a recording comes from here, so its file
/// cannot get those of another revision.
#[derive(Clone, Debug)]
pub struct Revision {
    pub(crate) number: u64,
    requested: Arc<RequestedSession>,
    pub(crate) applied: Arc<AppliedSession>,
    pub(crate) record: Arc<SessionRecord>,
}

impl Revision {
    /// `number` counts the changes of the settings within the session, from 0.
    pub fn new(
        number: u64,
        requested: RequestedSession,
        applied: AppliedSession,
    ) -> Result<Self, UnstorableSession> {
        let record = SessionRecord::new(number, requested.clone(), applied.clone())?;
        Ok(Self {
            number,
            requested: Arc::new(requested),
            applied: Arc::new(applied),
            record: Arc::new(record),
        })
    }

    /// Whether these are the settings that the open cameras have reported.
    fn is_of(&self, opened: &Opened) -> bool {
        let reported = self.requested.applied(&opened.applied);
        reported.is_ok_and(|reported| reported == *self.applied)
    }

    /// Also compare settings the camera readback does not contain, such as
    /// trigger export and the front connector selected for acknowledgement.
    pub(crate) fn check_request(&self, request: Option<&OpenRequest>) -> Result<(), PlanError> {
        let request = request.ok_or(PlanError::OtherSettings)?;
        let requested = &request.cameras;
        if let Some(extra) = requested
            .keys()
            .find(|name| !self.settings().cameras.contains_key(name))
        {
            return Err(PlanError::OtherCameras(*extra));
        }
        let cameras = self.settings().cameras.iter();
        for (name, camera) in cameras {
            let camera_request = requested.get(name).ok_or(PlanError::OtherCameras(*name))?;
            let requested = &camera_request.hardware_id;
            if *requested != camera.hardware_id {
                return Err(PlanError::OtherHardware {
                    camera: *name,
                    opened: requested.clone(),
                    planned: camera.hardware_id.clone(),
                });
            }
        }
        if *request != OpenRequest::from(self.requested.settings()) {
            return Err(PlanError::ChangedHardware);
        }
        Ok(())
    }

    pub(crate) fn check_tuning(&self, current: &Self) -> Result<(), PlanError> {
        if self.number <= current.number
            || !current
                .applied
                .with_tuned_values(&self.requested.tuned_values())
                .is_ok_and(|request| request == *self.requested)
        {
            return Err(PlanError::OtherSettings);
        }
        Ok(())
    }

    /// The controller checks the discovered sensor maximum. An Opened reply
    /// only lets us check that the new area contains the original crop.
    pub(crate) fn check_preview(
        &self,
        current: &Self,
        target: CameraName,
    ) -> Result<(), PlanError> {
        let mut allowed = current.applied.tuned_values();
        let wanted = self.requested.settings();
        let Some(camera) = wanted.cameras.get(&target) else {
            return Err(PlanError::OtherCameras(target));
        };
        let crop = current
            .settings()
            .cameras
            .get(&target)
            .ok_or(PlanError::OtherCameras(target))?
            .settings
            .readout_region;
        let region = camera.settings.readout_region;
        if self.number != current.number
            || region.x() != 0
            || region.y() != 0
            || region.width() < crop.x() + crop.width()
            || region.height() < crop.y() + crop.height()
            || wanted.hardware.frame_rate_hz > allowed.frame_rate_hz
        {
            return Err(PlanError::OtherSettings);
        }
        allowed.cameras.get_mut(&target).unwrap().readout_region =
            region.to_array().map(|pixels| pixels as f64);
        allowed.frame_rate_hz = wanted.hardware.frame_rate_hz;
        // Rebuild from committed settings to exclude draft edits, including
        // changes to the recording window that would prevent recovery.
        if !current
            .applied
            .with_tuned_values(&allowed)
            .is_ok_and(|request| request == *self.requested)
            || self.settings().pixel_format != wanted.pixel_format
            || wanted.cameras.iter().any(|(name, camera)| {
                self.settings().cameras.get(name).is_none_or(|actual| {
                    actual.settings.readout_region != camera.settings.readout_region
                        || actual.settings.reverse_horizontal != camera.settings.reverse_horizontal
                        || actual.settings.reverse_vertical != camera.settings.reverse_vertical
                })
            })
        {
            return Err(PlanError::OtherSettings);
        }
        Ok(())
    }

    pub(crate) fn matches_startup(&self, startup: &Startup) -> bool {
        let settings = self.settings();
        let recording = &settings.recording;
        startup.configuration_sha256 == self.applied.sha256()
            && startup.requested_configuration_sha256 == self.requested.sha256()
            && startup.frame_rate_hz == Some(settings.hardware.frame_rate_hz)
            && startup.camera_count == settings.cameras.len() as u64
            && startup.pre_trigger_frames == u64::from(recording.window.pre_trigger_frames())
            && startup.post_trigger_frames == u64::from(recording.window.post_trigger_frames())
            && startup.capacity.recording_capacity.get() == recording.recording_capacity
            && startup.capacity.outstanding_segments == 0
            && serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(
                self.applied.canonical_json(),
            )
            .as_ref()
            .ok()
                == Some(&startup.resolved_configuration)
            && serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(
                self.requested.canonical_json(),
            )
            .as_ref()
            .ok()
                == Some(&startup.requested_configuration)
    }

    pub(crate) fn settings(&self) -> &Settings {
        self.applied.settings()
    }
}

/// How long the session waits for what may never come.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Without a good reading of the pulse counter, of each transport counter or of the front
    /// input. Only the time counts in which the camera process sends images.
    pub counters: Duration,
    /// For counts that do not change any more after the frame triggers were stopped.
    /// Also bounds the wait for the last acknowledgement once raised during shutdown.
    pub final_counts: Duration,
    /// For the writers once the cameras are closed. It begins again whenever one of them
    /// has reached something, and grows with the images that they still have.
    pub writers: Duration,
    /// So much is written in each second at least, unless the disk hangs.
    pub written_bytes_per_second: u64,
    /// For outstanding filename reservations after a recovery start and for
    /// checking the run directory at the end.
    pub files: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            counters: Duration::from_secs(5),
            final_counts: Duration::from_secs(3),
            writers: Duration::from_secs(60),
            written_bytes_per_second: 5_000_000,
            files: Duration::from_secs(10),
        }
    }
}

/// A session whose cameras are open and have their image slots.
#[derive(Clone, Debug)]
pub struct Plan {
    pub revision: Revision,
    pub run_id: RunId,
    /// What the camera process said about the open cameras.
    pub opened: Opened,
    /// The acknowledgement output as `acknowledgement-startup` announced it.
    pub route: AcknowledgementRoute,
    /// For each recording. The number of recordings that are written at once is a setting.
    pub writer_threads: NonZeroUsize,
    pub limits: Limits,
}

/// The facts about the cameras, always in the same order.
#[derive(Debug)]
pub(crate) struct Cameras {
    pub names: Vec<CameraName>,
    /// Hardware IDs, as events and recordings name the cameras.
    pub ids: Vec<String>,
    pub timings: Vec<CameraTiming>,
    pub roles: Vec<PulseRole>,
    /// The channel of each camera, and that of the generator.
    pub channels: Vec<u8>,
    pub generator_channel: u8,
    pub rate: FrameRate,
    pub deadline: Duration,
    /// Between two readings of the counts without pulses.
    pub quiet: Duration,
    pub reading_interval: Duration,
}

impl Cameras {
    pub fn reopened(revision: &Revision, first: &Opened, next: &Opened) -> Result<Self, PlanError> {
        Self::replacement(revision, first, next, false)
    }

    /// Verify the hardware before deciding whether a settings refusal
    /// allows another open. A refused group may lack camera speed readings
    /// and never reports the board or generator.
    pub(crate) fn check_identity(
        first: &Opened,
        reply: Result<&Opened, &OpenRefusal>,
    ) -> Result<(), PlanError> {
        let (applied, cameras) = match reply {
            Ok(next) => {
                if first.board != next.board
                    || first.generator != next.generator
                    || first.cameras.len() != next.cameras.len()
                    || first.applied.cameras.len() != next.applied.cameras.len()
                {
                    return Err(PlanError::ChangedHardware);
                }
                (&next.applied, &next.cameras)
            }
            Err(refusal) => {
                // A fresh process has no earlier Open and has not seen Start.
                if matches!(
                    refusal.error,
                    CameraError::NotPossibleNow(_) | CameraError::UnsettledBaseline
                ) {
                    return Err(PlanError::InvalidOpenReply);
                }
                let Some(readback) = &refusal.readback else {
                    return Ok(());
                };
                (&readback.applied, &readback.cameras)
            }
        };
        if applied
            .cameras
            .keys()
            .any(|id| !first.applied.cameras.contains_key(id))
        {
            return Err(PlanError::ChangedHardware);
        }
        for (name, new) in cameras {
            let old = first.cameras.get(name).ok_or(PlanError::ChangedHardware)?;
            if old.serial != new.serial
                || old.model != new.model
                || old.connector != new.connector
                || old.channel != new.channel
            {
                return Err(PlanError::ChangedHardware);
            }
        }
        Ok(())
    }

    /// A planned change can alter the frame rate and dimensions and therefore
    /// the buffer allocation. Recovery and restoration require the old counts.
    pub(crate) fn replacement(
        revision: &Revision,
        first: &Opened,
        next: &Opened,
        changing: bool,
    ) -> Result<Self, PlanError> {
        Self::check_identity(first, Ok(next))?;
        if next.cameras.len() != revision.settings().cameras.len() {
            return Err(PlanError::ChangedHardware);
        }
        for (name, old) in &first.cameras {
            let new = next
                .cameras
                .get(name)
                .ok_or(PlanError::OtherCameras(*name))?;
            let expected_buffers = if changing {
                let settings = revision.settings();
                let camera = settings
                    .cameras
                    .get(name)
                    .ok_or(PlanError::OtherCameras(*name))?;
                let shape = ImageShape::new(camera.settings.readout_region, settings.pixel_format)
                    .map_err(|_| PlanError::OtherSettings)?;
                driver_buffers(shape, revision.requested.settings().hardware.frame_rate_hz)
            } else {
                old.driver_buffers
            };
            if expected_buffers != new.driver_buffers {
                return Err(PlanError::ChangedHardware);
            }
        }
        Self::new(revision, next)
    }

    pub fn new(revision: &Revision, opened: &Opened) -> Result<Self, PlanError> {
        let settings = revision.settings();
        if let Some(extra) = opened
            .cameras
            .keys()
            .find(|name| !settings.cameras.contains_key(name))
        {
            return Err(PlanError::OtherCameras(*extra));
        }
        let rate = FrameRate::from_hz(settings.hardware.frame_rate_hz)?;
        // The link can renegotiate on every opening. As in the driver,
        // allow for the generator rounding the requested rate either way.
        let required = settings
            .hardware
            .frame_rate_hz
            .max(revision.requested.settings().hardware.frame_rate_hz);
        if let Some(limit) = opened.board_hz
            && (!limit.is_finite() || limit < required)
        {
            return Err(PlanError::BoardRate { limit, required });
        }
        let mut cameras = Self {
            names: Vec::new(),
            ids: Vec::new(),
            timings: Vec::new(),
            roles: Vec::new(),
            channels: Vec::new(),
            generator_channel: 0,
            rate,
            deadline: Duration::ZERO,
            quiet: opened.shortest_quiet(),
            reading_interval: PulseRun::reading_interval(rate),
        };
        for (&name, camera) in &settings.cameras {
            let facts = opened
                .cameras
                .get(&name)
                .ok_or(PlanError::OtherCameras(name))?;
            if facts.serial != camera.hardware_id {
                return Err(PlanError::OtherHardware {
                    camera: name,
                    opened: facts.serial.clone(),
                    planned: camera.hardware_id.clone(),
                });
            }
            // Connector and DMA numbering are independent. Each must still
            // identify exactly one camera in this opening.
            if facts.connector == 0
                || opened.cameras.range(..name).any(|(_, prior)| {
                    prior.channel == facts.channel || prior.connector == facts.connector
                })
            {
                return Err(PlanError::CameraRoute(name));
            }
            let exposure_us = camera.settings.exposure_time_us;
            let timing = CameraTiming::new(exposure_us, facts.sensor_readout_us)?;
            cameras.names.push(name);
            cameras.ids.push(camera.hardware_id.clone());
            cameras.timings.push(timing);
            cameras.channels.push(facts.channel);
            cameras.roles.push(if name == opened.generator {
                cameras.generator_channel = facts.channel;
                PulseRole::Generator
            } else {
                PulseRole::Follower
            });
        }
        if !cameras.names.contains(&opened.generator) {
            return Err(PlanError::OtherCameras(opened.generator));
        }
        if !revision.is_of(opened) {
            return Err(PlanError::OtherSettings);
        }
        let deadline = capture_deadline(rate, &cameras.timings);
        cameras.deadline = deadline.max(opened.shortest_group_limit());
        Ok(cameras)
    }

    /// One value for each camera, by its hardware ID.
    pub fn by_id<T>(&self, values: impl IntoIterator<Item = T>) -> BTreeMap<String, T> {
        self.ids.iter().cloned().zip(values).collect()
    }
}

/// Why no session is possible with these cameras.
#[derive(Debug)]
pub enum PlanError {
    Timing(InvalidTiming),
    ChangedHardware,
    InvalidOpenReply,
    /// The reported link cannot carry the requested and applied frame rates.
    BoardRate {
        limit: f64,
        required: f64,
    },
    NotRecovering,
    /// The settings and the open cameras do not both have this one.
    OtherCameras(CameraName),
    /// A camera must have its own connector and DMA channel.
    CameraRoute(CameraName),
    /// The images of this camera would be stored under the hardware ID of another one.
    OtherHardware {
        camera: CameraName,
        opened: String,
        planned: String,
    },
    /// The recordings would be described with settings that the cameras do not have.
    OtherSettings,
    /// A thread of the session could not be started.
    Thread(std::io::Error),
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BoardRate { limit, required } => write!(
                f,
                "the frame grabber reports a limit of {limit} Hz for a session requiring {required} Hz"
            ),
            Self::ChangedHardware => {
                f.write_str("the board, camera group or acknowledgement route changed")
            }
            Self::InvalidOpenReply => {
                f.write_str("the camera process gave an invalid reply to its first open request")
            }
            Self::NotRecovering => f.write_str("the session cannot start another acquisition"),
            Self::Timing(error) => error.fmt(f),
            Self::CameraRoute(camera) => write!(
                f,
                "{camera} does not have a distinct connector and DMA channel"
            ),
            Self::OtherCameras(camera) => {
                write!(f, "{camera} is not both in the settings and open")
            }
            Self::OtherHardware {
                camera,
                opened,
                planned,
            } => write!(
                f,
                "{camera} was opened as {opened}, but the settings say {planned}"
            ),
            Self::OtherSettings => {
                f.write_str("the settings are not those that the open cameras have reported")
            }
            Self::Thread(error) => write!(f, "cannot start a thread: {error}"),
        }
    }
}

impl std::error::Error for PlanError {}

impl From<InvalidTiming> for PlanError {
    fn from(error: InvalidTiming) -> Self {
        Self::Timing(error)
    }
}
