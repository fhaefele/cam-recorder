//! The acknowledgement of a request, as the log and the recording tell it.

use crate::Excerpt;
use cam_recorder_events::{
    Acknowledgement, AcknowledgementPhase, AcknowledgementRoute, HostNanos, RouteDetails,
};
use cam_recorder_recording::{Attributes, stored_text::MAX_ATTRIBUTE_BYTES};

/// The way of the acknowledgement out of the computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LoggedRoute {
    pub(crate) validated: bool,
    /// Nothing if there was no route, or if a recording cannot have them.
    pub(crate) details: Option<Excerpt>,
}

impl LoggedRoute {
    pub(crate) fn new(route: Option<&AcknowledgementRoute>) -> Self {
        Self {
            validated: route.is_some_and(|route| route.validated),
            details: route.and_then(|route| shown(&route.details)),
        }
    }

    pub(crate) fn held_bytes(&self) -> usize {
        self.details.as_ref().map_or(0, Excerpt::held_bytes)
    }
}

/// Always in the same form, whoever wrote them. Nothing if the writer leaves such
/// long ones out of a recording.
fn shown(details: &RouteDetails) -> Option<Excerpt> {
    let text = serde_json::to_string(details).ok()?;
    (text.len() <= MAX_ATTRIBUTE_BYTES).then(|| Excerpt::new(&text))
}

/// The pulse on the output.
#[derive(Debug, Default)]
pub(crate) struct LoggedPulse {
    /// The start and the end of switching it on.
    pub(crate) high_ns: Option<[HostNanos; 2]>,
    pub(crate) end: Option<PulseEnd>,
}

/// What only the line knows that tells the end of the pulse.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PulseEnd {
    pub(crate) low_ns: [Option<HostNanos>; 2],
    pub(crate) has_failed: bool,
}

impl LoggedPulse {
    /// Returns whether the line agrees with the ones before it.
    pub(crate) fn take(&mut self, event: &Acknowledgement) -> bool {
        let high_ns = [event.high_started_ns, event.high_completed_ns];
        let has_same_start = *self.high_ns.get_or_insert(high_ns) == high_ns;
        if event.phase != AcknowledgementPhase::Completed {
            return has_same_start;
        }
        let end = || PulseEnd {
            low_ns: [event.low_started_ns, event.low_completed_ns],
            has_failed: event.failure.is_some(),
        };
        has_same_start && *self.end.get_or_insert_with(end) == end()
    }
}

/// What a recording says about it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StoredAcknowledgement {
    pub(crate) high_ns: [Option<i128>; 2],
    /// Nothing if the output was not switched back, for which the file has a zero.
    pub(crate) low_ns: [Option<i128>; 2],
    pub(crate) has_failed: Option<bool>,
    pub(crate) route_validated: Option<bool>,
    /// Nothing if they are no details that a log can have.
    pub(crate) route_details: Option<Excerpt>,
}

impl StoredAcknowledgement {
    pub(crate) fn of(trigger: &Attributes) -> Self {
        let time = |name: &str| trigger.integer(&format!("acknowledgement_{name}_ns"));
        let details = trigger.text("acknowledgement_route_startup_json");
        let details = details.and_then(|text| serde_json::from_str(text).ok());
        let failure = trigger.text("acknowledgement_failure");
        Self {
            high_ns: ["high_started", "high_completed"].map(time),
            low_ns: ["low_started", "low_completed"].map(|name| time(name).filter(|ns| *ns != 0)),
            has_failed: failure.map(|failure| !failure.is_empty()),
            route_validated: trigger.boolean("acknowledgement_route_startup_validated"),
            route_details: details.as_ref().and_then(shown),
        }
    }

    pub(crate) fn held_bytes(&self) -> usize {
        self.route_details.as_ref().map_or(0, Excerpt::held_bytes)
    }
}
