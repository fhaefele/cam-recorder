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
    pub frames: Vec<Option<Received<H>>>,
}

/// What the driver gave for one frame.
pub type Received<H> = Result<Frame<H>, FailedFrame>;

impl<H> Group<H> {
    /// When the program had the last of these frames, as far as that is known.
    pub(crate) fn received_ns(&self) -> Option<HostNanos> {
        let frames = self.frames.iter().flatten();
        frames
            .filter_map(|frame| Facts::of(frame).received_ns)
            .max()
    }

    /// Whether the receive time of every frame is known.
    pub(crate) fn has_receive_times(&self) -> bool {
        let mut frames = self.frames.iter().flatten();
        frames.all(|frame| Facts::of(frame).received_ns.is_some())
    }
}

/// A frame with a usable image.
#[derive(Debug)]
pub struct Frame<H> {
    /// Counts the deliveries of the camera.
    pub frame_id: u64,
    /// End of the transfer. `None` if the driver does not know it.
    pub timestamp_ns: Option<DeviceNanos>,
    /// When the driver gave the frame. Read the clock directly after that, and not after
    /// the image was copied or a message about it arrived.
    ///
    /// The newest one of a group ties the group to the readings of the pulse counter.
    /// An earlier time than the real one could prove a wrong group, and a later one
    /// delays every proof. The newest one of a [`Boundary`] is also stored with the
    /// trigger.
    ///
    /// Every frame of a camera has a later time than the one before. Another one ends the
    /// session, because then the clock or the origin of the frames is wrong.
    pub received_ns: HostNanos,
    pub image: H,
}

/// A frame without a usable image. The driver reported something for it, so it is not the
/// same as a camera that delivered nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedFrame {
    /// Like [`Frame::frame_id`]. `None` if the driver did not tell. It counts as one frame,
    /// and the next one is expected to have the number after the missing one.
    ///
    /// The driver may have had no frame at all. Then later ones do not fit their groups any
    /// more, so end the acquisition with this group. A good frame of another camera in this
    /// group can still finish the proof of an earlier segment. After that nothing proves a
    /// segment that is not proven yet, also not the counts of the
    /// [end](crate::Selector::end_acquisition).
    pub frame_id: Option<u64>,
    /// Like [`Frame::timestamp_ns`].
    pub timestamp_ns: Option<DeviceNanos>,
    /// Like [`Frame::received_ns`], when the driver reported the damage. `None` if nobody
    /// read the clock then. No reading of the pulse counter proves anything after such a
    /// frame until the next group has come.
    pub received_ns: Option<HostNanos>,
    pub damage: Damage,
}

/// What is known about any frame that the driver gave.
#[derive(Clone, Copy)]
pub(crate) struct Facts<'a> {
    pub frame_id: Option<u64>,
    pub timestamp_ns: Option<DeviceNanos>,
    pub received_ns: Option<HostNanos>,
    pub damage: Option<&'a Damage>,
}

impl<'a> Facts<'a> {
    pub fn of<H>(received: &'a Received<H>) -> Self {
        match received {
            Ok(frame) => Self {
                frame_id: Some(frame.frame_id),
                timestamp_ns: frame.timestamp_ns,
                received_ns: Some(frame.received_ns),
                damage: None,
            },
            Err(failed) => Self {
                frame_id: failed.frame_id,
                timestamp_ns: failed.timestamp_ns,
                received_ns: failed.received_ns,
                damage: Some(&failed.damage),
            },
        }
    }
}

/// The last frame of a camera.
#[derive(Clone, Copy, Default)]
pub(crate) struct LastFrame {
    /// The last number that is known.
    pub frame_id: Option<u64>,
    /// Frames without a number since then.
    unnumbered: u64,
    pub received_ns: Option<HostNanos>,
}

impl LastFrame {
    /// The number that the next frame has if none is lost.
    pub fn next_id(&self) -> Option<u64> {
        self.frame_id?.checked_add(self.unnumbered)?.checked_add(1)
    }

    pub fn follow(&mut self, frame: Facts<'_>) {
        if frame.frame_id.is_some() {
            (self.frame_id, self.unnumbered) = (frame.frame_id, 0);
        } else {
            self.unnumbered += 1;
        }
        self.received_ns = frame.received_ns.or(self.received_ns);
    }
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
            let frame = frame.as_ref()?.as_ref().ok()?;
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
    /// The receive time of these cameras is not later than before.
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
                    "the receive time of frames did not advance for {}",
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
