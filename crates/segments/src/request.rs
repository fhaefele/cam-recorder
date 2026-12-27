use cam_recorder_events::{Decision, HostNanos, RejectionReason, RequestSource, SegmentRef};
use cam_recorder_timing::CaptureGroups;
use std::sync::Arc;

/// Something that asks for a recording.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TriggerRequest {
    pub source: RequestSource,
    pub detected_ns: HostNanos,
    /// The key or signal edge that is configured for this source.
    pub configured_input: Arc<str>,
    /// The input began while the history was filling, although it ended later.
    /// A key sequence takes several bytes and must not record in that case.
    pub began_while_filling: bool,
    pub route: Option<Route>,
}

/// The acknowledgement route at the time of a request, as a recording stores it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub validated: bool,
    /// The details as JSON.
    pub details_json: Arc<str>,
}

/// The answer to a request before its boundary is known.
#[derive(Debug)]
#[must_use]
pub enum Admission {
    /// Reserve a file name, observe every complete group that is already queued
    /// and then call [`commit`](crate::Selector::commit), or
    /// [`refuse`](crate::Selector::refuse) if one of these steps fails.
    Admitted(Ticket),
    Refused(Decision),
}

/// The one request that is being decided. All others are refused until it is
/// given back.
#[derive(Debug)]
#[must_use = "other requests are refused until the ticket is given back"]
pub struct Ticket {
    pub(crate) request: TriggerRequest,
}

/// Why an admitted request cannot be committed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Obstacle {
    /// The queued groups could not be observed, or not in time.
    BoundaryUnavailable,
    /// The text says why there is no file name.
    FilenameUnavailable(String),
}

impl Obstacle {
    pub(crate) fn into_reason(self) -> (RejectionReason, Option<String>) {
        match self {
            Self::BoundaryUnavailable => (RejectionReason::BoundaryUnavailable, None),
            Self::FilenameUnavailable(error) => (RejectionReason::FilenameUnavailable, Some(error)),
        }
    }
}

/// What turns an admitted request into a Recording Trigger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commitment {
    /// The group of [`Selector::boundary`](crate::Selector::boundary) for which
    /// the file name was chosen.
    pub boundary_group: CaptureGroups,
    pub segment: SegmentRef,
    pub decided_ns: HostNanos,
    pub committed_ns: HostNanos,
}
