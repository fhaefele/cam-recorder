use cam_recorder_events::{DeviceNanos, Fault, FaultEvidence, FrameStatus, HostNanos};
use cam_recorder_timing::{CaptureGroups, CaptureId};

/// The next frame of every camera.
#[derive(Debug)]
pub struct Group<H> {
    /// The start that the frames belong to. It comes from where they were
    /// received, see [`CaptureId`].
    pub capture: CaptureId,
    /// One entry per camera, in the order given to the selector. `None` if the
    /// camera delivered nothing before the capture deadline.
    pub frames: Vec<Option<Frame<H>>>,
}

impl<H> Group<H> {
    /// When the program had the last of these frames.
    pub(crate) fn received_ns(&self) -> Option<HostNanos> {
        let frames = self.frames.iter().flatten();
        frames.map(|frame| frame.received_ns).max()
    }
}

#[derive(Debug)]
pub struct Frame<H> {
    /// Counts the deliveries of the camera.
    pub frame_id: u64,
    /// End of the transfer. `None` if the driver does not know it.
    pub timestamp_ns: Option<DeviceNanos>,
    /// When the driver gave the frame or reported its damage. Read the clock directly
    /// after that, and not after the image was copied or a message about it arrived.
    ///
    /// The newest one of a group ties the group to the readings of the pulse counter.
    /// An earlier time than the real one could prove a wrong group, and a later one
    /// delays every proof. The newest one of a [`Boundary`] is also stored with the
    /// trigger.
    ///
    /// `frame_id` alone gives the order of the frames. So two frames of a camera may
    /// have the same time, but an earlier one than before ends the session, because then
    /// the clock or the origin of the frames is wrong.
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
    pub group: CaptureGroups,
    /// The newest receive time within the group.
    pub timestamp_ns: HostNanos,
    /// One per camera.
    pub frame_ids: Vec<u64>,
}

impl Boundary {
    /// Nothing if a camera has no usable image in this group.
    pub(crate) fn of<H>(group: &Group<H>, name: &CaptureGroups) -> Option<Self> {
        let frames = group.frames.iter().map(|frame| {
            let frame = frame.as_ref()?;
            frame.image.as_ref().ok()?;
            Some((frame.frame_id, frame.received_ns))
        });
        let (frame_ids, times): (Vec<_>, Vec<_>) =
            frames.collect::<Option<Vec<_>>>()?.into_iter().unzip();
        Some(Self {
            group: name.clone(),
            timestamp_ns: times.into_iter().max()?,
            frame_ids,
        })
    }
}

/// Why a group cannot follow the ones before it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InvalidGroup {
    CameraCount {
        expected: usize,
        actual: usize,
    },
    /// The receive time of these cameras went back.
    ReceiveTime {
        cameras: Vec<usize>,
    },
}

impl InvalidGroup {
    pub fn to_fault(&self, camera_ids: &[String]) -> Fault {
        let reason = match self {
            Self::CameraCount { expected, actual } => {
                format!("expected frames of {expected} cameras but got {actual}")
            }
            Self::ReceiveTime { cameras } => {
                let ids: Vec<&str> = cameras.iter().map(|&c| camera_ids[c].as_str()).collect();
                format!(
                    "the receive time of frames went back for {}",
                    ids.join(", ")
                )
            }
        };
        Fault {
            reason,
            evidence: FaultEvidence::InvalidObservation {},
        }
    }
}
