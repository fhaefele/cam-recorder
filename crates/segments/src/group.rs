use cam_recorder_events::{FrameStatus, HostNanos};
use std::{fmt, num::NonZeroU32};

/// The number of frames that every camera contributes to a segment. The session
/// configuration limits them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Windows {
    pub pre_trigger_frames: u32,
    pub post_trigger_frames: NonZeroU32,
}

impl Windows {
    pub const fn total(self) -> usize {
        self.pre_trigger_frames as usize + self.post_trigger_frames.get() as usize
    }
}

/// What all cameras delivered for one Frame Trigger, as far as is known.
#[derive(Debug)]
pub struct Group<H> {
    /// Position since the pulses started, from 0. The pairing check counts the
    /// same way.
    pub index: u64,
    /// One entry per camera, in the order given to the selector.
    pub frames: Vec<Frame<H>>,
}

#[derive(Debug)]
pub struct Frame<H> {
    /// When the host received the frame or noticed its loss.
    pub received_ns: HostNanos,
    pub delivery: Delivery<H>,
}

#[derive(Debug)]
pub enum Delivery<H> {
    Accepted {
        frame_id: u64,
        image: H,
    },
    /// The position is taken, but there is no usable image.
    Lost(LostFrame),
}

/// A frame that the transport reported as lost or damaged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LostFrame {
    pub kind: LossKind,
    pub frame_id: Option<u64>,
    pub error_code: Option<i64>,
    pub error_description: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LossKind {
    Dropped,
    Corrupt,
    Incomplete,
    FailedBuffer,
}

impl From<LossKind> for FrameStatus {
    fn from(kind: LossKind) -> Self {
        match kind {
            LossKind::Dropped => Self::Dropped,
            LossKind::Corrupt => Self::Corrupt,
            LossKind::Incomplete => Self::Incomplete,
            LossKind::FailedBuffer => Self::FailedBuffer,
        }
    }
}

impl<H> Frame<H> {
    pub fn frame_id(&self) -> Option<u64> {
        match &self.delivery {
            Delivery::Accepted { frame_id, .. } => Some(*frame_id),
            Delivery::Lost(lost) => lost.frame_id,
        }
    }

    pub fn image(&self) -> Option<&H> {
        match &self.delivery {
            Delivery::Accepted { image, .. } => Some(image),
            Delivery::Lost(_) => None,
        }
    }
}

/// The last complete group before a possible Trigger Frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Boundary {
    pub group: u64,
    /// The newest receive time within the group.
    pub timestamp_ns: HostNanos,
    /// One per camera.
    pub frame_ids: Vec<u64>,
}

impl Boundary {
    /// Nothing if a camera has no usable frame in this group.
    pub(crate) fn of<H>(group: &Group<H>) -> Option<Self> {
        let frame_ids = group.frames.iter().map(|frame| match frame.delivery {
            Delivery::Accepted { frame_id, .. } => Some(frame_id),
            Delivery::Lost(_) => None,
        });
        Some(Self {
            group: group.index,
            timestamp_ns: group.frames.iter().map(|frame| frame.received_ns).max()?,
            frame_ids: frame_ids.collect::<Option<_>>()?,
        })
    }
}

/// A group that cannot follow the ones before it. The session has to fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidGroup {
    /// Groups were skipped, repeated or counted from another start.
    Index {
        expected: u64,
        actual: u64,
    },
    CameraCount {
        expected: usize,
        actual: usize,
    },
    /// The receive time of this camera did not increase.
    ReceiveTime {
        camera: usize,
    },
}

impl fmt::Display for InvalidGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Index { expected, actual } => {
                write!(f, "expected camera group {expected} but got {actual}")
            }
            Self::CameraCount { expected, actual } => {
                write!(f, "expected frames of {expected} cameras but got {actual}")
            }
            Self::ReceiveTime { .. } => {
                f.write_str("frame timestamps must increase monotonically per camera")
            }
        }
    }
}

impl std::error::Error for InvalidGroup {}
