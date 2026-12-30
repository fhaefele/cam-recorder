//! Startup, readiness, tuning and the end of a session.

use super::{
    AcknowledgementOutput, CleanupStage, ErrorType, LifecycleState, RequestGate, RoiCorrection,
    StopReason, Stopped,
};
use crate::Diagnostic;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::num::NonZeroU64;

/// The facts of an event that has none beyond the common ones.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoFacts {}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionStart {
    pub configuration_path: String,
    pub run_directory: String,
}

/// The recording slots of a session and how many of them are in use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capacity {
    pub recording_capacity: NonZeroU64,
    pub outstanding_segments: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Startup {
    pub configuration_path: String,
    pub run_directory: String,
    pub run_id: String,
    pub filename_template: String,
    /// Of the applied configuration in its canonical form.
    pub configuration_sha256: String,
    pub effective_configuration_path: String,
    pub camera_count: u64,
    /// Maximum helpers for compression or verification per simultaneous writer.
    /// The writer itself and any background writeback thread are separate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer_helpers_per_worker: Option<u64>,
    #[serde(flatten)]
    pub capacity: Capacity,
    /// Unknown if a log has `null`, which stands for a number that is not finite.
    pub frame_rate_hz: Option<f64>,
    pub pre_trigger_frames: u64,
    pub post_trigger_frames: u64,
    pub keyboard_binding: Option<String>,
    pub front_gpio_enabled: bool,
    pub resolved_configuration: Map<String, Value>,
    pub requested_configuration: Map<String, Value>,
    pub requested_configuration_sha256: String,
    pub machine: Machine,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    pub node: String,
    pub platform: String,
    pub cpu_count: Option<u64>,
}

/// The memory and disk space that the session needs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourcePreflight {
    pub payload_bytes: u64,
    pub live_pre_trigger_bytes: u64,
    pub overlap_bytes: u64,
    pub acquisition_buffer_bytes: u64,
    pub writer_overhead_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_worker_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_worker_cpu_percent: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub player_bytes: Option<u64>,
    pub safety_margin_bytes: u64,
    pub peak_memory_bytes: u64,
    pub disk_artifact_bytes: u64,
    pub disk_total_bytes: u64,
}

/// The settings that were read back from the cameras and the frame grabber.
///
/// `board`, `ports` and `cameras` hold what the hardware offers, which differs
/// between models.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HardwareConfiguration {
    pub board: Map<String, Value>,
    pub camera_ids: Vec<String>,
    pub ports: Map<String, Value>,
    pub grab_strategy: String,
    pub cameras: Map<String, Value>,
}

/// The electrical configuration of the front GPIO, as read back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontGpio {
    pub signal_mode: String,
    pub input_bias: String,
    pub output_inversion: String,
    pub front_gpi1_high: bool,
    pub front_gpo1_source: String,
}

/// How accepted requests are acknowledged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcknowledgementRoute {
    pub validated: bool,
    pub details: RouteDetails,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteDetails {
    pub adapter: String,
    #[serde(flatten)]
    pub gpio: FrontGpio,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PreviewReady {
    pub url: String,
    pub run_directory: String,
    /// The command that makes the preview available on another machine.
    pub ssh_forwarding: Option<String>,
}

/// Something the operator should know that does not change the verdict on a recording.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Notice {
    pub message: String,
}

/// Recording continues without a preview.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PreviewFailure {
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Lifecycle {
    pub state: LifecycleState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_gate: Option<RequestGate>,
}

/// Whether a Recording Trigger Request would be accepted now. Written only
/// when it changes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TriggerEligibility {
    pub eligible: bool,
    pub outstanding_segments: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TuningLocked {
    #[serde(flatten)]
    pub capacity: Capacity,
    /// Fresh history available before accepting requests. Absent in older logs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_trigger_frames: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TuningUnlocked {
    /// Older sessions can restart cameras without changing the acquisition index.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub explicit_restarts: bool,
}

/// Written on the retiring acquisition, with its revision and actual output state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TuningRestarting {
    pub next_acquisition_index: NonZeroU64,
    #[serde(flatten)]
    pub stopped: Stopped,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConfigurationApplied {
    pub configuration_sha256: String,
    pub resolved_configuration: Map<String, Value>,
    pub requested_configuration: Map<String, Value>,
    /// The path of the TOML file with the applied settings.
    pub snapshot: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TuningOperationFailed {
    /// The identifier that the browser gave the command.
    pub operation: String,
    pub action: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<Diagnostic>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TuningRoiContext {
    pub camera_id: String,
    pub temporary_configuration: Map<String, Value>,
}

/// The result of a search for settings that the cameras accept.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TuningRoiSuggestion {
    pub camera_id: String,
    pub correction: RoiCorrection,
    /// `validated-suggestion` or `unavailable`.
    pub kind: String,
    pub configuration: Option<Map<String, Value>>,
    pub attempts: Vec<Value>,
    pub reason: Option<String>,
    pub maximum_established: bool,
}

/// The error that ends the session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionFailure {
    pub error_type: ErrorType,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<Diagnostic>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CleanupFailure {
    pub stage: CleanupStage,
    pub error_type: ErrorType,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShutdownRequested {
    pub reason: StopReason,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShutdownComplete {
    pub summary: RecordingSummary,
    #[serde(flatten)]
    pub stopped: Stopped,
}

impl ShutdownComplete {
    /// A session that ended before any camera was opened.
    pub fn without_hardware() -> Self {
        Self {
            summary: RecordingSummary::default(),
            stopped: Stopped {
                acknowledgement_output: AcknowledgementOutput::NotOpened,
                frame_triggers_stopped: None,
                outstanding_segments: 0,
            },
        }
    }
}

/// What became of every request of a session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "SummaryFields", into = "SummaryFields")]
pub struct RecordingSummary {
    pub saved_valid: u64,
    pub saved_invalid: u64,
    pub incomplete: u64,
    /// Accepted segments that are in no recording, or whose fate is unknown.
    pub publication_failures: u64,
    pub rejected: u64,
}

impl RecordingSummary {
    /// Every accepted segment has exactly one of the four results.
    pub fn accepted(&self) -> u64 {
        self.results().try_into().unwrap_or(u64::MAX)
    }

    /// The sum of the four results. Damaged counts can exceed 64 bits.
    fn results(&self) -> u128 {
        [
            self.saved_valid,
            self.saved_invalid,
            self.incomplete,
            self.publication_failures,
        ]
        .map(u128::from)
        .iter()
        .sum()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SummaryFields {
    accepted: u64,
    saved_valid: u64,
    saved_invalid: u64,
    incomplete: u64,
    publication_failures: u64,
    rejected: u64,
}

impl From<RecordingSummary> for SummaryFields {
    fn from(summary: RecordingSummary) -> Self {
        Self {
            accepted: summary.accepted(),
            saved_valid: summary.saved_valid,
            saved_invalid: summary.saved_invalid,
            incomplete: summary.incomplete,
            publication_failures: summary.publication_failures,
            rejected: summary.rejected,
        }
    }
}

impl TryFrom<SummaryFields> for RecordingSummary {
    type Error = String;

    fn try_from(fields: SummaryFields) -> Result<Self, String> {
        let summary = Self {
            saved_valid: fields.saved_valid,
            saved_invalid: fields.saved_invalid,
            incomplete: fields.incomplete,
            publication_failures: fields.publication_failures,
            rejected: fields.rejected,
        };
        if summary.results() == fields.accepted.into() {
            Ok(summary)
        } else {
            Err(format!(
                "the summary counts {} accepted segments but {} results",
                fields.accepted,
                summary.results()
            ))
        }
    }
}
