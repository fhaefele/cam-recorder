use crate::Route;
use cam_recorder_events::{HostNanos, RejectionLimit, RejectionReason, RequestSource};
use std::{collections::HashSet, mem, sync::Arc};

/// The most rejected requests that one recording lists.
pub const MAX_REJECTION_ROWS: usize = 100_000;

/// The most bytes that the different texts of one column may take in a
/// recording, with 4 more for the length of each.
pub const MAX_REJECTION_TEXT_BYTES: usize = 4 << 20;

/// The length prefix of a stored text.
const TEXT_OVERHEAD_BYTES: usize = 4;

/// A Recording Trigger Request that was not accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejection {
    pub detected_ns: HostNanos,
    pub decided_ns: HostNanos,
    pub source: RequestSource,
    pub reason: RejectionReason,
    pub configured_input: Arc<str>,
    pub route: Option<Route>,
}

/// The rejected requests since the handoff of the previous segment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rejections {
    /// Sorted by detection time, decision time, source, reason and input.
    pub rows: Vec<Rejection>,
    /// Requests that are only in the session log.
    pub omitted: u64,
    /// The limit that the first omitted request exceeded.
    pub limit: Option<RejectionLimit>,
}

/// Collects rejections in decision order until one exceeds a limit of the
/// recording. From then on they are only counted, so memory stays bounded.
#[derive(Debug, Default)]
pub(crate) struct RejectionHistory {
    pending: Rejections,
    inputs: DistinctTexts,
    routes: DistinctTexts,
}

impl RejectionHistory {
    /// Returns the limit that keeps the request out of the recording.
    pub fn push(&mut self, rejection: Rejection) -> Option<RejectionLimit> {
        if self.pending.limit.is_none() {
            self.pending.limit = self.keep(rejection).err();
        }
        if self.pending.limit.is_some() {
            self.pending.omitted += 1;
        }
        self.pending.limit.clone()
    }

    fn keep(&mut self, mut rejection: Rejection) -> Result<(), RejectionLimit> {
        if self.pending.rows.len() == MAX_REJECTION_ROWS {
            return Err(RejectionLimit::Rows);
        }
        rejection.configured_input = self
            .inputs
            .share(rejection.configured_input)
            .ok_or(RejectionLimit::ConfiguredInput)?;
        if let Some(route) = &mut rejection.route {
            route.details_json = self
                .routes
                .share(route.details_json.clone())
                .ok_or(RejectionLimit::AcknowledgementRoute)?;
        } else {
            // A missing route is stored as an empty text.
            self.routes
                .share("".into())
                .ok_or(RejectionLimit::AcknowledgementRoute)?;
        }
        self.pending.rows.push(rejection);
        Ok(())
    }

    pub fn take(&mut self) -> Rejections {
        let mut rejections = mem::take(self).pending;
        rejections.rows.sort_by(|a, b| {
            let key = |r: &Rejection| (r.detected_ns, r.decided_ns);
            key(a)
                .cmp(&key(b))
                .then_with(|| a.source.as_str().cmp(b.source.as_str()))
                .then_with(|| a.reason.as_str().cmp(b.reason.as_str()))
                .then_with(|| a.configured_input.cmp(&b.configured_input))
        });
        rejections
    }
}

/// The dictionary of a text column.
#[derive(Debug, Default)]
struct DistinctTexts {
    texts: HashSet<Arc<str>>,
    bytes: usize,
}

impl DistinctTexts {
    /// Returns the stored copy of a text, or nothing if it does not fit.
    fn share(&mut self, text: Arc<str>) -> Option<Arc<str>> {
        if let Some(known) = self.texts.get(&text) {
            return Some(known.clone());
        }
        let bytes = self.bytes + TEXT_OVERHEAD_BYTES + text.len();
        if bytes > MAX_REJECTION_TEXT_BYTES {
            return None;
        }
        self.bytes = bytes;
        self.texts.insert(text.clone());
        Some(text)
    }
}
