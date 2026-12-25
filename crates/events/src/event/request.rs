//! Recording Trigger Requests, their decision and their acknowledgement.

use super::{
    AcknowledgementPhase, AcknowledgementRoute, BoundaryStage, Capacity, ErrorType, RejectionLimit,
    RejectionReason, RequestSource, SegmentRef,
};
use crate::{
    HostNanos,
    clock::zero_is_none,
    json::{explicit, nullable},
};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;

/// A Recording Trigger Request and the decision about it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RequestFields", into = "RequestFields")]
pub struct Request {
    pub source: RequestSource,
    pub detected_ns: HostNanos,
    /// The key or signal edge that was configured for this source.
    pub configured_input: String,
    pub decision_timestamp_ns: HostNanos,
    /// The slots after the decision.
    pub capacity: Capacity,
    pub route: RequestRoute,
    pub decision: Decision,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    Accepted {
        segment: SegmentRef,
        boundary_committed_ns: HostNanos,
    },
    Rejected {
        reason: RejectionReason,
        /// The request is only in the session log and not in a recording,
        /// because this limit of the recording is reached.
        limit: Option<RejectionLimit>,
        /// Details of the reason, such as why no file name was available.
        error: Option<String>,
    },
}

/// The acknowledgement route at the time of a request.
#[derive(Clone, Debug, PartialEq)]
pub enum RequestRoute {
    /// The one of the last `acknowledgement-startup` event of this acquisition.
    AsAnnounced,
    /// Another one, or none.
    Changed(Option<AcknowledgementRoute>),
}

impl RequestRoute {
    /// `announced` is the route of the last `acknowledgement-startup` event
    /// that was written in the same acquisition.
    pub fn new(
        announced: Option<&AcknowledgementRoute>,
        current: Option<AcknowledgementRoute>,
    ) -> Self {
        if current.is_some() && announced == current.as_ref() {
            Self::AsAnnounced
        } else {
            Self::Changed(current)
        }
    }
}

const ACCEPTED: &str = "accepted";

#[derive(Serialize, Deserialize)]
struct RequestFields {
    source: RequestSource,
    detected_ns: HostNanos,
    configured_input: String,
    decision: String,
    #[serde(flatten)]
    capacity: Capacity,
    decision_timestamp_ns: HostNanos,
    #[serde(deserialize_with = "nullable")]
    rejection_reason: Option<String>,
    #[serde(deserialize_with = "nullable")]
    boundary_committed_ns: Option<HostNanos>,
    /// Empty for a rejected request.
    event_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    capture_acquisition_index: Option<NonZeroU64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    configuration_revision: Option<u64>,
    #[serde(
        default,
        deserialize_with = "explicit",
        skip_serializing_if = "Option::is_none"
    )]
    acknowledgement_route_startup: Option<Option<AcknowledgementRoute>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rejection_limit: Option<RejectionLimit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl From<Request> for RequestFields {
    fn from(request: Request) -> Self {
        let mut fields = Self {
            source: request.source,
            detected_ns: request.detected_ns,
            configured_input: request.configured_input,
            decision: ACCEPTED.into(),
            capacity: request.capacity,
            decision_timestamp_ns: request.decision_timestamp_ns,
            rejection_reason: None,
            boundary_committed_ns: None,
            event_id: String::new(),
            capture_acquisition_index: None,
            configuration_revision: None,
            acknowledgement_route_startup: match request.route {
                RequestRoute::AsAnnounced => None,
                RequestRoute::Changed(route) => Some(route),
            },
            rejection_limit: None,
            error: None,
        };
        match request.decision {
            Decision::Accepted {
                segment,
                boundary_committed_ns,
            } => {
                fields.boundary_committed_ns = Some(boundary_committed_ns);
                fields.event_id = segment.event_id.into();
                fields.capture_acquisition_index = Some(segment.capture_acquisition_index);
                fields.configuration_revision = Some(segment.configuration_revision);
            }
            Decision::Rejected {
                reason,
                limit,
                error,
            } => {
                fields.decision = reason.into();
                fields.rejection_reason = Some(fields.decision.clone());
                fields.rejection_limit = limit;
                fields.error = error;
            }
        }
        fields
    }
}

impl TryFrom<RequestFields> for Request {
    type Error = String;

    fn try_from(fields: RequestFields) -> Result<Self, String> {
        let decision = if fields.decision == ACCEPTED {
            let required = |key| format!("an accepted request needs {key}");
            Decision::Accepted {
                segment: SegmentRef {
                    event_id: fields
                        .event_id
                        .try_into()
                        .map_err(|_| required("event_id"))?,
                    capture_acquisition_index: fields
                        .capture_acquisition_index
                        .ok_or_else(|| required("capture_acquisition_index"))?,
                    configuration_revision: fields
                        .configuration_revision
                        .ok_or_else(|| required("configuration_revision"))?,
                },
                boundary_committed_ns: fields
                    .boundary_committed_ns
                    .ok_or_else(|| required("boundary_committed_ns"))?,
            }
        } else if fields
            .rejection_reason
            .is_none_or(|reason| reason.is_empty())
        {
            return Err("a rejected request needs rejection_reason".into());
        } else {
            Decision::Rejected {
                reason: fields.decision.into(),
                limit: fields.rejection_limit,
                error: fields.error,
            }
        };
        Ok(Self {
            source: fields.source,
            detected_ns: fields.detected_ns,
            configured_input: fields.configured_input,
            decision_timestamp_ns: fields.decision_timestamp_ns,
            capacity: fields.capacity,
            route: match fields.acknowledgement_route_startup {
                None => RequestRoute::AsAnnounced,
                Some(route) => RequestRoute::Changed(route),
            },
            decision,
        })
    }
}

/// No complete group of frames could be fixed as the boundary of a segment.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BoundaryUnavailable {
    pub source: RequestSource,
    pub stage: BoundaryStage,
    pub error_type: ErrorType,
    pub message: String,
}

/// The pulse on the acknowledgement output for an accepted request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Acknowledgement {
    #[serde(flatten)]
    pub segment: SegmentRef,
    pub phase: AcknowledgementPhase,
    #[serde(deserialize_with = "nullable")]
    pub failure: Option<String>,
    /// The failure was reported before.
    pub repeated_failure: bool,
    pub high_started_ns: HostNanos,
    pub high_completed_ns: HostNanos,
    /// Nothing until the output is switched back.
    #[serde(with = "zero_is_none")]
    pub low_started_ns: Option<HostNanos>,
    #[serde(with = "zero_is_none")]
    pub low_completed_ns: Option<HostNanos>,
}
