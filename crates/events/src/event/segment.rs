//! What happens to an accepted Recording Segment until its slot is free again.

use super::{CameraTimings, Capacity, DrainReason, FrameIdSource, FrameStatus, PerCamera};
use super::{FrameSource, LifecycleState, TransportCounters};
use crate::{DeviceNanos, clock::seconds, json::nullable};
use serde::{Deserialize, Serialize};
use std::{fmt, num::NonZeroU64, time::Duration};

/// The identity of an accepted segment: the absolute path that was reserved for
/// its recording. It stays the same for an incomplete recording, which is
/// stored under another name.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct EventId(String);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EmptyEventId;

impl EventId {
    pub fn new(id: impl Into<String>) -> Result<Self, EmptyEventId> {
        let id = id.into();
        if id.is_empty() {
            Err(EmptyEventId)
        } else {
            Ok(Self(id))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for EventId {
    type Error = EmptyEventId;

    fn try_from(id: String) -> Result<Self, EmptyEventId> {
        Self::new(id)
    }
}

impl From<EventId> for String {
    fn from(id: EventId) -> Self {
        id.0
    }
}

impl fmt::Display for EventId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for EmptyEventId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("event_id must not be empty")
    }
}

impl std::error::Error for EmptyEventId {}

/// An accepted segment and the state of the session when it was accepted.
///
/// Later events of the segment repeat these values, also after a recovery or a
/// change of settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentRef {
    pub event_id: EventId,
    pub capture_acquisition_index: NonZeroU64,
    pub configuration_revision: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaptureComplete {
    #[serde(flatten)]
    pub segment: SegmentRef,
    pub frame_counts: PerCamera<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "kebab-case")]
pub enum FrameLoss {
    /// A single frame that did not arrive intact.
    Observed(ObservedLoss),
    /// The verdict over all frames of a segment, also if none was lost.
    SegmentSummary(SegmentLosses),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ObservedLoss {
    pub camera_id: String,
    #[serde(deserialize_with = "nullable")]
    pub frame_id: Option<u64>,
    #[serde(deserialize_with = "nullable")]
    pub timestamp_ns: Option<DeviceNanos>,
    pub status: FrameStatus,
    pub source: FrameSource,
    #[serde(deserialize_with = "nullable")]
    pub error_code: Option<i64>,
    #[serde(deserialize_with = "nullable")]
    pub error_description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SegmentLosses {
    #[serde(flatten)]
    pub segment: SegmentRef,
    pub valid: bool,
    pub losses: Vec<String>,
    /// How many further losses the session log left out to bound the line.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub losses_omitted: u64,
    /// The only loss is an acknowledgement failure that was reported before.
    pub repeated_failure: bool,
}

fn is_zero(count: &u64) -> bool {
    *count == 0
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WriterStart {
    #[serde(flatten)]
    pub segment: SegmentRef,
    pub path: String,
    pub outstanding_segments: u64,
}

/// The recording is verified and stored under its final name.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WriterComplete {
    #[serde(flatten)]
    pub segment: SegmentRef,
    pub path: String,
    #[serde(flatten)]
    pub validity: Validity,
    /// Image bytes and 16 bytes for the evidence of every frame.
    pub uncompressed_bytes: u64,
    #[serde(with = "seconds")]
    pub write_duration_seconds: Duration,
}

/// The keys `valid` and `failure_cause`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "ValidityFields", into = "ValidityFields")]
pub enum Validity {
    Valid,
    /// The cause is the text that is stored in the recording.
    Invalid {
        cause: String,
    },
}

#[derive(Serialize, Deserialize)]
struct ValidityFields {
    valid: bool,
    #[serde(deserialize_with = "nullable")]
    failure_cause: Option<String>,
}

impl From<Validity> for ValidityFields {
    fn from(validity: Validity) -> Self {
        let (valid, failure_cause) = match validity {
            Validity::Valid => (true, None),
            Validity::Invalid { cause } => (false, Some(cause)),
        };
        Self {
            valid,
            failure_cause,
        }
    }
}

impl TryFrom<ValidityFields> for Validity {
    type Error = &'static str;

    fn try_from(fields: ValidityFields) -> Result<Self, Self::Error> {
        match (fields.valid, fields.failure_cause) {
            (true, None) => Ok(Self::Valid),
            (false, Some(cause)) => Ok(Self::Invalid { cause }),
            (true, Some(_)) => Err("a valid recording has a failure_cause"),
            (false, None) => Err("an invalid recording has no failure_cause"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WriterFailure {
    #[serde(flatten)]
    pub segment: SegmentRef,
    pub error: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SegmentIncompleteQueued {
    #[serde(flatten)]
    pub segment: SegmentRef,
    pub path: String,
}

/// The capture ended early and what was captured is stored as incomplete.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SegmentIncomplete {
    #[serde(flatten)]
    pub segment: SegmentRef,
    pub path: String,
    pub failure_cause: String,
    pub frame_counts: PerCamera<u64>,
    pub camera_timing: CameraTimings,
}

/// The recording slot of a segment is free again.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapacityReleased {
    #[serde(flatten)]
    pub segment: SegmentRef,
    #[serde(flatten)]
    pub capacity: Capacity,
}

/// The recorder was armed again after a recording was finished.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PublicationContinuity {
    #[serde(flatten)]
    pub segment: SegmentRef,
    #[serde(flatten)]
    pub handoff: Handoff,
    pub recorder_state: LifecycleState,
    pub frame_ids_after: PerCamera<u64>,
    #[serde(deserialize_with = "nullable")]
    pub transport_counters_after: Option<PerCamera<TransportCounters>>,
}

/// A recording was finished and the recorder was not armed again after it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PublicationDrained {
    #[serde(flatten)]
    pub segment: SegmentRef,
    #[serde(flatten)]
    pub handoff: Handoff,
    pub reason: DrainReason,
    /// Always false.
    pub rearm_expected: bool,
}

/// The state of acquisition when a segment was handed to its writer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Handoff {
    pub frame_ids_before: PerCamera<u64>,
    pub frame_id_sources: PerCamera<FrameIdSource>,
    #[serde(deserialize_with = "nullable")]
    pub transport_counters_before: Option<PerCamera<TransportCounters>>,
    pub transport_counter_errors: CounterErrors,
}

/// Why the transport counters could not be read at the handoff and after it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CounterErrors {
    #[serde(deserialize_with = "nullable")]
    pub before: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub after: Option<String>,
}
