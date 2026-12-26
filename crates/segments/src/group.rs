use cam_recorder_events::{DeviceNanos, FrameStatus, HostNanos};
use std::fmt;

/// The next frame of every camera.
#[derive(Debug)]
pub struct Group<H> {
    /// Position since the pulses started, from 0.
    pub index: u64,
    /// One entry per camera, in the order given to the selector. `None` if the
    /// camera delivered nothing before the capture deadline.
    pub frames: Vec<Option<Frame<H>>>,
}

#[derive(Debug)]
pub struct Frame<H> {
    /// Counts the deliveries of the camera.
    pub frame_id: u64,
    /// End of the transfer. `None` if the driver does not know it.
    pub timestamp_ns: Option<DeviceNanos>,
    /// When the host received the frame or noticed its damage.
    pub received_ns: HostNanos,
    pub image: Result<H, Damage>,
}

/// Why a frame has no usable image, as the driver reported it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Damage {
    pub kind: DamageKind,
    pub error_code: Option<i64>,
    pub error_description: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DamageKind {
    Dropped,
    Corrupt,
    Incomplete,
    FailedBuffer,
}

impl From<DamageKind> for FrameStatus {
    fn from(kind: DamageKind) -> Self {
        match kind {
            DamageKind::Dropped => Self::Dropped,
            DamageKind::Corrupt => Self::Corrupt,
            DamageKind::Incomplete => Self::Incomplete,
            DamageKind::FailedBuffer => Self::FailedBuffer,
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
    /// Nothing if a camera has no usable image in this group.
    pub(crate) fn of<H>(group: &Group<H>) -> Option<Self> {
        let frames = group.frames.iter().map(|frame| {
            let frame = frame.as_ref()?;
            frame.image.as_ref().ok()?;
            Some((frame.frame_id, frame.received_ns))
        });
        let (frame_ids, times): (Vec<_>, Vec<_>) =
            frames.collect::<Option<Vec<_>>>()?.into_iter().unzip();
        Some(Self {
            group: group.index,
            timestamp_ns: times.into_iter().max()?,
            frame_ids,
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
