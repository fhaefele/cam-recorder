//! What happens to an accepted Recording Segment until its slot is free again.

use super::{CameraTimings, Capacity, DrainReason, FrameIdSource, FrameStatus, PerCamera};
use super::{FrameSource, LifecycleState, TransportCounters};
use crate::{DeviceNanos, HostNanos, clock::seconds};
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
    /// Host time of the last image in the window, before any wait for
    /// acknowledgement or pairing. Older logs have only the event time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_received_ns: Option<HostNanos>,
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
    pub frame_id: Option<u64>,
    pub timestamp_ns: Option<DeviceNanos>,
    pub status: FrameStatus,
    pub source: FrameSource,
    pub error_code: Option<i64>,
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
    /// Present for a measured session writer. Earlier logs lack this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<Box<WriterTiming>>,
}

/// One segment on a session writer, including time waiting for permission.
/// Durations are elapsed nanoseconds on the same host clock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriterTiming {
    /// Actual entry on the worker, after dispatch by the session.
    pub worker_started_ns: HostNanos,
    pub queue_wait_ns: u64,
    /// From worker entry through verification and sync of the temporary file.
    pub initial_store_ns: u64,
    #[serde(flatten)]
    pub store: StoreTiming,
    /// Additional work if the session changed the verdict before publication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewrite_ns: Option<u64>,
    /// From initial storage until the successful publish order, excluding rewrites.
    pub publication_wait_ns: u64,
    /// Taking permission, giving the file its name and making that name durable.
    pub publication_ns: u64,
}

/// Selected parts of the initial store, in nanoseconds. Helper counts are the
/// numbers of threads successfully started for each stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreTiming {
    /// Wall time for all image chunks, including joining the workers.
    pub image_stage_ns: u64,
    /// Sum of elapsed times loading and encoding chunks across helpers. This
    /// overlaps writes and can exceed the elapsed time of the entire stage.
    pub compression_work_ns: u64,
    pub compression_helpers: usize,
    /// HDF5 chunk writes and periodic flushes. The disk may still be busy.
    pub chunk_write_ns: u64,
    /// Comparing the file before and after marking it complete.
    pub verify_incomplete_ns: u64,
    pub verify_incomplete_helpers: usize,
    pub verify_complete_ns: u64,
    pub verify_complete_helpers: usize,
    /// Final sync of the verified temporary file.
    pub sync_ns: u64,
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
    pub transport_counters_before: Option<PerCamera<TransportCounters>>,
    pub transport_counter_errors: CounterErrors,
}

/// Why the transport counters could not be read at the handoff and after it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CounterErrors {
    pub before: Option<String>,
    pub after: Option<String>,
}
