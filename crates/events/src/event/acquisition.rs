//! The health of acquisition, its faults and the recovery from them.

use super::{
    AcknowledgementOutput, ErrorType, FrameIdSource, FrameSource, FrameStatus, PerCamera,
    SegmentRef, StopReason,
};
use crate::{DeviceNanos, Diagnostic, Event, HostNanos, clock::seconds, json::Fields};
use serde::{
    Deserialize, Serialize,
    de::{DeserializeOwned, Error},
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
    time::Duration,
};

/// In `acquisition-stopped`, prefix the camera's counter name with this in
/// [`TransportCounters::raw_diagnostics`] for its rise since opening the camera.
/// Omit unknown rises and those that do not fit. They never prove frame loss.
pub const LINK_ERROR_RISE_PREFIX: &str = "link_error_rise.";

/// Counters of the CoaXPress transport of one camera. `None` means that a
/// counter could not be read, which is not the same as zero.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportCounters {
    pub trigger_input_count: Option<u64>,
    pub camera_trigger_output_count: Option<u64>,
    pub overflow_count: Option<u64>,
    pub camera_frame_lost_count: Option<u64>,
    pub camera_frame_corrupt_count: Option<u64>,
    pub trigger_ack_missing_count: Option<u64>,
    pub period_limit_violations: Option<u64>,
    pub frame_trigger_missed_count: Option<u64>,
    pub missing_camera_response_count: Option<u64>,
    /// Why a counter could not be read, by its key.
    pub unavailable_reasons: BTreeMap<String, String>,
    /// Values that were read but prove nothing, by their key.
    pub raw_diagnostics: BTreeMap<String, Option<i64>>,
}

impl TransportCounters {
    /// An overflow invalidates the number but proves that the counter rose
    /// if a previous reading was known. Other unavailable readings do not.
    pub const OVERFLOWED: &str = "the counter overflowed";
}

/// A reading of the transport counters, at most once per second.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IntegrityCounters {
    /// Host time just before reading the first camera. The event itself can
    /// arrive later, after more images. Older logs have only the event time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampled_at_ns: Option<HostNanos>,
    pub error: Option<String>,
    /// The keys of the counters without a value.
    pub unavailable: PerCamera<Vec<String>>,
    pub unavailable_reasons: PerCamera<BTreeMap<String, String>>,
    pub raw_diagnostics: PerCamera<BTreeMap<String, Option<i64>>>,
}

/// The regularity of the frames of one camera. This is a diagnostic. No value
/// makes a segment invalid.
///
/// JSON has no number for a result that is not finite. It is written as `null`
/// and reads back as unknown.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FrameTiming {
    pub configured_rate_hz: Option<f64>,
    /// Over the last 64 frames, by the clock in `clock_source`.
    pub observed_rate_hz: Option<f64>,
    /// Over the last 64 frames, by the host clock.
    pub receive_rate_hz: Option<f64>,
    pub clock_source: String,
    pub observed_frames: u64,
    pub frame_id_gaps: u64,
    pub nonmonotonic_timestamps: u64,
    pub longest_interval_ns: u64,
    pub drift_ns: i64,
    /// Over the whole acquisition, despite the name.
    pub segment_rate_hz: Option<f64>,
    pub interval_stddev_ns: Option<f64>,
    /// Intervals longer than the capture timeout.
    pub stall_count: u64,
    pub drift_ppm: Option<f64>,
    pub sustained_drift: bool,
}

pub type CameraTimings = PerCamera<FrameTiming>;

/// Written with the counter reports at startup, about once per second during
/// capture and with the last reading after pulses stop.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CameraTiming {
    pub cameras: CameraTimings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<DeliveryTiming>,
    /// Missing if Live is disabled or its state was busy at this sample.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<PreviewTiming>,
}

/// Cumulative since Live started, across camera restarts. Subtract snapshots
/// to measure rates and average encoding time over an interval.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewTiming {
    pub elapsed_ns: u64,
    /// Pages present at this sample, including requests still in progress.
    pub clients: u64,
    /// Image groups published by the preview thread.
    pub encoded_groups: u64,
    /// Wall time preparing the overview, crops and comparisons of published
    /// groups. Excludes copying from capture, the focus loupe and network I/O.
    pub encode_ns: u64,
    /// Replies selected with images, counted once per client request. A
    /// response can still fail in transit or be discarded by the browser.
    pub image_responses: u64,
    /// Groups missed by Live under load, independent of recording integrity.
    pub dropped_groups: u64,
}

/// Host-clock durations for the last 256 fully delivered image groups at most,
/// within this acquisition. Windows may overlap. Omitted before the first group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryTiming {
    pub groups: u64,
    /// Copying all cameras of a group into the recorder's image pool.
    pub copy: GroupDuration,
    /// Obtaining the destination slot, including any wait for a free one.
    pub slot: GroupDuration,
    /// From the group's arrival in the recorder to the session taking it.
    pub backlog: GroupDuration,
}

/// Nearest-rank percentiles. A duration over one configured frame period
/// counts as late. This is diagnostic only and does not imply a lost image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupDuration {
    pub p50_ns: u64,
    pub p99_ns: u64,
    pub max_ns: u64,
    pub late: u64,
}

/// Evidence that frames were lost, damaged or assigned to the wrong Frame
/// Trigger.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Fault {
    pub reason: String,
    #[serde(flatten)]
    pub evidence: FaultEvidence,
}

/// The key `kind` and the facts of that kind.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", try_from = "Fields")]
pub enum FaultEvidence {
    /// A transport counter that counts faults has increased.
    Transport(Box<TransportFault>),
    /// A frame arrived with a status other than accepted.
    FailedObservation(ObservationFault),
    /// The identifier of a frame does not follow the one before it.
    DeliveryIdDiscontinuity(ObservationFault),
    /// The correspondence of frames to Frame Triggers could not be established.
    FrameTriggerCorrespondence(CorrespondenceFault),
    /// A camera delivered fewer frames than Frame Triggers were generated.
    SkippedFrameTriggers(SkippedFrameTriggers),
    AcquisitionError {
        error_type: ErrorType,
    },
    InvalidObservation {},
    MissingGroupMember {
        expected: Vec<String>,
        observed: Vec<String>,
    },
    /// A kind of a later version with its facts, so that the event around it
    /// stays readable. The recorder itself never writes it.
    #[serde(untagged)]
    Other {
        kind: String,
        #[serde(flatten)]
        facts: Fields,
    },
}

impl TryFrom<Fields> for FaultEvidence {
    type Error = serde_json::Error;

    fn try_from(mut facts: Fields) -> Result<Self, Self::Error> {
        fn take<T: DeserializeOwned>(
            facts: &mut Fields,
            key: &'static str,
        ) -> Result<T, serde_json::Error> {
            let value = facts.remove(key).ok_or_else(|| Error::missing_field(key))?;
            serde_json::from_value(value)
        }
        fn all<T: DeserializeOwned>(facts: Fields) -> Result<T, serde_json::Error> {
            serde_json::from_value(Value::Object(facts))
        }

        let kind: String = take(&mut facts, "kind")?;
        Ok(match &*kind {
            "transport" => Self::Transport(all(facts)?),
            "failed-observation" => Self::FailedObservation(all(facts)?),
            "delivery-id-discontinuity" => Self::DeliveryIdDiscontinuity(all(facts)?),
            "frame-trigger-correspondence" => Self::FrameTriggerCorrespondence(all(facts)?),
            "skipped-frame-triggers" => Self::SkippedFrameTriggers(all(facts)?),
            "acquisition-error" => Self::AcquisitionError {
                error_type: take(&mut facts, "error_type")?,
            },
            "invalid-observation" => Self::InvalidObservation {},
            "missing-group-member" => Self::MissingGroupMember {
                expected: take(&mut facts, "expected")?,
                observed: take(&mut facts, "observed")?,
            },
            _ => Self::Other { kind, facts },
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TransportFault {
    pub camera_id: String,
    /// Minimum known increases, by counter name.
    pub increments: BTreeMap<String, u64>,
    /// Counters that fell or overflowed, proving a fault of unknown size.
    /// New faults always have this field, even when empty. Earlier version 2
    /// logs omit it and can report numeric increases with 16-bit wrapping.
    #[serde(
        default,
        deserialize_with = "unknown_increments",
        skip_serializing_if = "Option::is_none"
    )]
    pub unknown_increments: Option<BTreeSet<String>>,
    pub before: TransportCounters,
    pub after: TransportCounters,
}

// Only an omitted field denotes the old format. Reject an explicit null.
fn unknown_increments<'de, D: serde::Deserializer<'de>>(
    reader: D,
) -> Result<Option<BTreeSet<String>>, D::Error> {
    BTreeSet::deserialize(reader).map(Some)
}

impl TransportFault {
    /// The increases as shown in the session status and run report.
    pub fn describe_increments(&self) -> String {
        let known = self
            .increments
            .iter()
            .map(|(name, count)| format!("{name} +{count}"));
        let unknown = self
            .unknown_increments
            .iter()
            .flatten()
            .map(|name| format!("{name} increased by an unknown amount"));
        known.chain(unknown).collect::<Vec<_>>().join(", ")
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ObservationFault {
    pub camera_id: String,
    pub previous_frame_id: Option<u64>,
    pub frame_id: Option<u64>,
    pub source: FrameSource,
    pub frame_id_source: FrameIdSource,
    pub status: FrameStatus,
    pub error_code: Option<i64>,
    pub error_description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CorrespondenceFault {
    pub frame_intervals_ns: PerCamera<i64>,
    pub frame_period_ns: u64,
    pub frame_ids: PerCamera<Option<u64>>,
    pub frame_timestamps_ns: PerCamera<DeviceNanos>,
    /// Cameras whose timing can locate at most one independently counted skip
    /// after a prefix cleared by the pulse comparison. A sustained transfer
    /// delay can produce the same intervals without any skipped pulse.
    /// Absent in older logs or without evidence for the location.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub corroborated_skips: Vec<String>,
}

/// The counts of one camera since the start of the acquisition.
///
/// A camera skips a Frame Trigger if the trigger packet is lost on its cable.
/// Its frame identifiers continue without a gap, so only these counts and the
/// transfer times show it. The counts do not tell when it happened. Unless
/// [`CorrespondenceFault::corroborated_skips`] explains the count in the same
/// acquisition, any of its recordings can have frames of different Frame
/// Triggers in one group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedFrameTriggers {
    /// The serial number.
    pub camera_id: String,
    pub generated_frame_triggers: u64,
    pub delivered_frames: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Fields")]
pub struct IntegrityFault {
    /// The segment that the fault spoils, if it is known. With or without it, the
    /// fault also spoils every other one of its acquisition whose request or
    /// `capture-complete` is written after it. A fault that is found later must
    /// name the segment that it spoils, and one that spoils none must not name
    /// one. See [the rules for a recorder](crate#what-a-recorder-has-to-write).
    #[serde(flatten)]
    pub segment: Option<SegmentRef>,
    #[serde(flatten)]
    pub fault: Fault,
}

impl TryFrom<Fields> for IntegrityFault {
    type Error = serde_json::Error;

    /// A flattened `Option` would read a damaged segment as none at all.
    fn try_from(mut fields: Fields) -> Result<Self, Self::Error> {
        const IDENTITY: [&str; 2] = ["event_id", "capture_acquisition_index"];
        let has_segment = IDENTITY.iter().any(|&key| fields.contains_key(key));
        let segment = has_segment
            .then(|| SegmentRef::deserialize(&fields))
            .transpose()?;
        // What is left are the facts of the fault, also those of a later version.
        fields.retain(|key, _| !Event::KEYS.contains(&&**key) && !IDENTITY.contains(&&**key));
        Ok(Self {
            segment,
            fault: Fault::deserialize(Value::Object(fields))?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AcquisitionStopped {
    /// `None` if the Frame Triggers could not be stopped for certain.
    pub frame_triggers_stopped: Option<bool>,
    pub preallocated_image_bytes: u64,
    pub camera_timing: CameraTimings,
    pub capture_timeout_ms: u64,
    pub frame_ids: PerCamera<u64>,
    pub frame_id_sources: PerCamera<FrameIdSource>,
    pub trigger_eligible: bool,
    pub observed_counts: PerCamera<u64>,
    pub observation_losses: u64,
    pub outstanding_segments: u64,
    pub transport_counters: Option<PerCamera<TransportCounters>>,
    pub transport_counter_error: Option<String>,
    pub integrity_faults: Vec<Fault>,
    pub preview_failure_message: Option<String>,
    pub ready_frame_counts: Option<PerCamera<u64>>,
    pub ready_frame_count_error: Option<String>,
    #[serde(flatten)]
    pub resources: ProcessResources,
}

/// The recorder and its child processes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProcessResources {
    pub processes: Vec<ProcessUsage>,
    /// The sum over all processes, which counts shared memory more than once.
    pub resident_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProcessUsage {
    pub pid: u32,
    pub resident_bytes: u64,
    #[serde(with = "seconds")]
    pub cpu_seconds: Duration,
    pub read_bytes: u64,
    pub write_bytes: u64,
}

/// Written while the session waits for its last recordings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PublicationMonitor {
    pub outstanding_segments: u64,
    #[serde(flatten)]
    pub resources: ProcessResources,
}

/// The state in which cameras and outputs were left.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stopped {
    pub acknowledgement_output: AcknowledgementOutput,
    /// `None` if no camera was opened, or if nobody knows whether they stopped.
    /// If they never started on open cameras, it is `true` after a stop that
    /// succeeded. A session is no success without that.
    pub frame_triggers_stopped: Option<bool>,
    pub outstanding_segments: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecoveryStarted {
    pub fault: Fault,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecoveryRestarting {
    pub next_acquisition_index: NonZeroU64,
}

/// The attempts since the first fault that has not been recovered from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecoveryEpisode {
    pub fault: Fault,
    pub episode_attempts: u64,
    pub elapsed_ns: u64,
}

/// The cameras could not be opened yet.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecoveryRetry {
    pub reason: String,
    #[serde(flatten)]
    pub episode: RecoveryEpisode,
}

/// The pre-trigger window is full again.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecoveryHistoryReady {
    pub pre_trigger_frames: u64,
    pub outstanding_segments: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecoveryComplete {
    pub pre_trigger_frames: u64,
    pub outstanding_segments: u64,
    /// False if the session continues in camera tuning.
    pub trigger_gate_open: bool,
    pub trigger_eligible: bool,
    #[serde(flatten)]
    pub episode: RecoveryEpisode,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecoveryCancelled {
    pub reason: StopReason,
    #[serde(flatten)]
    pub episode: RecoveryEpisode,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecoveryFailed {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<Diagnostic>,
    #[serde(flatten)]
    pub episode: RecoveryEpisode,
}
