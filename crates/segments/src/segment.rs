use crate::{Boundary, CameraAccounting, HandoffId, Loss, Received, Rejections, TriggerRequest};
use cam_recorder_events::{HostNanos, SegmentRef};
use cam_recorder_model::SegmentWindow;
use std::{borrow::Cow, sync::Arc};

/// The images of an accepted segment and how it came about.
///
/// The selector gives it away by value and keeps no image of it. Its outcome is
/// not a part of it, because that can change until the segment is published. See
/// [`Selector::clear_for_publication`](crate::Selector::clear_for_publication).
#[derive(Debug)]
pub struct Segment<H> {
    /// Counts accepted requests of the session from 1.
    pub recording_number: u64,
    pub identity: SegmentRef,
    pub window: SegmentWindow,
    pub trigger: TriggerEvidence,
    pub rejections: Rejections,
    pub(crate) cameras: Vec<CameraFrames<H>>,
    /// Released after the images, so that the selector can tell.
    pub(crate) in_use: Arc<()>,
}

impl<H> Segment<H> {
    /// One entry per camera, in the order given to the selector. The images stay
    /// here, because the slot of the segment is free only when they are released.
    pub fn cameras(&self) -> &[CameraFrames<H>] {
        &self.cameras
    }

    /// The [`Clearance`](crate::Clearance) of this segment has the same.
    pub fn handoff_id(&self) -> HandoffId {
        HandoffId(Arc::downgrade(&self.in_use))
    }
}

#[derive(Debug)]
pub struct CameraFrames<H> {
    pub camera_id: String,
    /// By position in the window. An incomplete segment has only the first
    /// ones.
    pub frames: Vec<Received<H>>,
    pub accounting: CameraAccounting,
}

/// How the segment was requested and acknowledged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TriggerEvidence {
    pub request: TriggerRequest,
    pub decided_ns: HostNanos,
    pub committed_ns: HostNanos,
    pub boundary: Boundary,
    pub acknowledgement: Acknowledgement,
}

/// The pulse on the acknowledgement output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Acknowledgement {
    pub high: OutputSwitch,
    pub low: OutputSwitch,
}

impl Acknowledgement {
    pub fn failure(&self) -> Option<String> {
        match (&self.high.failure, &self.low.failure) {
            (Some(high), Some(low)) if high != low => Some(format!("{high}; {low}")),
            (Some(failure), _) | (None, Some(failure)) => Some(failure.clone()),
            (None, None) => None,
        }
    }
}

/// One attempt to switch the acknowledgement output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputSwitch {
    pub started_ns: HostNanos,
    pub completed_ns: HostNanos,
    pub failure: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SegmentOutcome {
    /// Every camera has an image at every position, all groups are proven to be
    /// paired correctly, and nothing speaks against any of them.
    Valid,
    /// The window is full, but there is evidence against it.
    Invalid {
        /// The first one is the cause that is shown to the operator.
        first: Box<Loss>,
        further: Vec<Loss>,
    },
    /// The capture ended before the window was full, or frames of its end had
    /// to be taken away.
    Incomplete { cause: String, losses: Vec<Loss> },
}

impl SegmentOutcome {
    pub(crate) fn of_full_window(losses: Vec<Loss>) -> Self {
        let mut losses = losses.into_iter();
        match losses.next() {
            None => Self::Valid,
            Some(first) => Self::Invalid {
                first: Box::new(first),
                further: losses.collect(),
            },
        }
    }

    pub fn is_valid(&self) -> bool {
        matches!(self, Self::Valid)
    }

    /// Everything that speaks against the segment.
    pub fn losses(&self) -> impl Iterator<Item = &Loss> {
        let (first, further) = match self {
            Self::Valid => (None, &[][..]),
            Self::Invalid { first, further } => (Some(&**first), &further[..]),
            Self::Incomplete { losses, .. } => (None, &losses[..]),
        };
        first.into_iter().chain(further)
    }

    pub fn failure_cause(&self) -> Option<Cow<'_, str>> {
        match self {
            Self::Valid => None,
            Self::Invalid { first, .. } => Some(first.to_string().into()),
            Self::Incomplete { cause, .. } => Some(cause.into()),
        }
    }
}
