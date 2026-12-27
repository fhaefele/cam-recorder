mod acquisition;
mod names;
mod request;
mod segment;
mod session;

pub use acquisition::*;
pub use names::*;
pub use request::*;
pub use segment::*;
pub use session::*;

use crate::{
    HostNanos,
    json::{self, Fields},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, num::NonZeroU64};

/// One value for every camera, by hardware identity.
pub type PerCamera<T> = BTreeMap<String, T>;

/// Something that happened in a recording session.
///
/// The JSON object has the keys `event`, `event_version`, `monotonic_ns`,
/// `acquisition_index` and `configuration_revision`, and those of the body.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    /// When the event was emitted.
    pub monotonic_ns: HostNanos,
    /// The acquisition that was running. It starts at 1 and grows with every
    /// recovery or explicit tuning restart.
    pub acquisition_index: NonZeroU64,
    /// The settings that were active. It starts at 0 and grows with every
    /// applied change. An event of a [`SegmentRef`] is written with the
    /// revision of its segment instead.
    pub configuration_revision: u64,
    pub body: EventBody,
}

impl Event {
    pub const VERSION: u64 = 2;

    /// The keys that every event has.
    pub(crate) const KEYS: [&str; 5] = [
        "event",
        "event_version",
        "monotonic_ns",
        "acquisition_index",
        "configuration_revision",
    ];

    /// The settings revision in the JSON object: that of the segment, if the
    /// event is about one.
    pub(crate) fn written_revision(&self) -> u64 {
        self.body
            .segment()
            .map_or(self.configuration_revision, |segment| {
                segment.configuration_revision
            })
    }

    /// The event as one line of ASCII JSON, without the line end.
    pub fn to_json(&self) -> String {
        json::line(&self.encoded())
    }

    /// The event with the keys and values of its JSON object.
    pub(crate) fn encoded(&self) -> impl Serialize + '_ {
        #[derive(Serialize)]
        struct Line<'a> {
            event: &'static str,
            event_version: u64,
            monotonic_ns: HostNanos,
            acquisition_index: NonZeroU64,
            #[serde(skip_serializing_if = "Option::is_none")]
            configuration_revision: Option<u64>,
            #[serde(flatten)]
            body: &'a EventBody,
        }
        Line {
            event: self.body.name(),
            event_version: Self::VERSION,
            monotonic_ns: self.monotonic_ns,
            acquisition_index: self.acquisition_index,
            // The body of an event about a segment has it already.
            configuration_revision: self
                .body
                .segment()
                .is_none()
                .then(|| self.written_revision()),
            body: &self.body,
        }
    }
}

macro_rules! event_bodies {
    ($($(#[$meta:meta])* $variant:ident($body:ty) = $name:literal,)+) => {
        /// What happened, with the facts of that kind of event.
        #[derive(Clone, Debug, PartialEq, Serialize)]
        #[serde(untagged)]
        pub enum EventBody {
            $($(#[$meta])* $variant($body),)+
        }

        impl EventBody {
            /// The names of all events, as written to the key `event`.
            pub const NAMES: &[&str] = &[$($name),+];

            pub fn name(&self) -> &'static str {
                match self {
                    $(Self::$variant(_) => $name,)+
                }
            }

            /// Reads the facts of a named event, or nothing for an unknown name.
            pub(crate) fn from_fields(
                name: &str,
                fields: &Fields,
            ) -> Option<Result<Self, serde_json::Error>> {
                match name {
                    $($name => Some(<$body>::deserialize(fields).map(Self::$variant)),)+
                    _ => None,
                }
            }
        }
    };
}

event_bodies! {
    /// Always the first event.
    SessionStart(SessionStart) = "session-start",
    /// Cameras are open and configured. Written once for every acquisition.
    Startup(Box<Startup>) = "startup",
    ResourcePreflight(ResourcePreflight) = "resource-preflight",
    HardwareConfiguration(HardwareConfiguration) = "hardware-configuration",
    FrontGpioStartup(FrontGpio) = "front-gpio-startup",
    AcknowledgementStartup(AcknowledgementRoute) = "acknowledgement-startup",
    PreviewReady(PreviewReady) = "preview-ready",
    PreviewFailure(PreviewFailure) = "preview-failure",
    Notice(Notice) = "notice",
    Lifecycle(Lifecycle) = "lifecycle",
    TriggerEligibility(TriggerEligibility) = "trigger-eligibility",
    Request(Box<Request>) = "request",
    BoundaryUnavailable(BoundaryUnavailable) = "boundary-unavailable",
    Acknowledgement(Acknowledgement) = "acknowledgement",
    CaptureComplete(CaptureComplete) = "capture-complete",
    FrameLoss(FrameLoss) = "frame-loss",
    WriterStart(WriterStart) = "writer-start",
    WriterComplete(WriterComplete) = "writer-complete",
    WriterFailure(WriterFailure) = "writer-failure",
    SegmentIncompleteQueued(SegmentIncompleteQueued) = "segment-incomplete-queued",
    SegmentIncomplete(SegmentIncomplete) = "segment-incomplete",
    CapacityReleased(CapacityReleased) = "capacity-released",
    PublicationContinuity(Box<PublicationContinuity>) = "publication-continuity",
    PublicationDrained(Box<PublicationDrained>) = "publication-drained",
    PublicationMonitor(PublicationMonitor) = "publication-monitor",
    CameraTiming(CameraTiming) = "camera-timing",
    IntegrityCounters(IntegrityCounters) = "integrity-counters",
    IntegrityFault(Box<IntegrityFault>) = "integrity-fault",
    AcquisitionStopped(Box<AcquisitionStopped>) = "acquisition-stopped",
    RecoveryStarted(Box<RecoveryStarted>) = "recovery-started",
    RecoveryAcquisitionStopped(Stopped) = "recovery-acquisition-stopped",
    RecoveryRestarting(RecoveryRestarting) = "recovery-restarting",
    RecoveryRetry(Box<RecoveryRetry>) = "recovery-retry",
    RecoveryHistoryReady(RecoveryHistoryReady) = "recovery-history-ready",
    RecoveryComplete(Box<RecoveryComplete>) = "recovery-complete",
    RecoveryCancelled(Box<RecoveryCancelled>) = "recovery-cancelled",
    RecoveryFailed(Box<RecoveryFailed>) = "recovery-failed",
    ConfigurationApplied(ConfigurationApplied) = "configuration-applied",
    /// Tuning ended and requests are accepted again.
    TuningLocked(TuningLocked) = "tuning-locked",
    TuningUnlocked(TuningUnlocked) = "tuning-unlocked",
    TuningRestarting(TuningRestarting) = "tuning-restarting",
    /// The session TOML was replaced by the applied settings.
    TuningOverwrite(NoFacts) = "tuning-overwrite",
    /// The draft was replaced by the session TOML.
    TuningReload(NoFacts) = "tuning-reload",
    /// Rearming waits for the end of a key sequence.
    TuningRearmWaitingInput(NoFacts) = "tuning-rearm-waiting-input",
    TuningOperationFailed(TuningOperationFailed) = "tuning-operation-failed",
    TuningRoiContext(TuningRoiContext) = "tuning-roi-context",
    TuningRoiSuggestion(TuningRoiSuggestion) = "tuning-roi-suggestion",
    Failure(SessionFailure) = "failure",
    CleanupFailure(CleanupFailure) = "cleanup-failure",
    ShutdownRequested(ShutdownRequested) = "shutdown-requested",
    /// Always the last event.
    ShutdownComplete(ShutdownComplete) = "shutdown-complete",
}

impl EventBody {
    /// The accepted segment that the event is about.
    pub fn segment(&self) -> Option<&SegmentRef> {
        match self {
            Self::Request(request) => match &request.decision {
                Decision::Accepted { segment, .. } => Some(segment),
                Decision::Rejected { .. } => None,
            },
            Self::Acknowledgement(event) => Some(&event.segment),
            Self::CaptureComplete(event) => Some(&event.segment),
            Self::FrameLoss(FrameLoss::SegmentSummary(event)) => Some(&event.segment),
            Self::WriterStart(event) => Some(&event.segment),
            Self::WriterComplete(event) => Some(&event.segment),
            Self::WriterFailure(event) => Some(&event.segment),
            Self::SegmentIncompleteQueued(event) => Some(&event.segment),
            Self::SegmentIncomplete(event) => Some(&event.segment),
            Self::CapacityReleased(event) => Some(&event.segment),
            Self::PublicationContinuity(event) => Some(&event.segment),
            Self::PublicationDrained(event) => Some(&event.segment),
            Self::IntegrityFault(event) => event.segment.as_ref(),
            _ => None,
        }
    }
}
