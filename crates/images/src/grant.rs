use std::{collections::BTreeSet, error::Error, fmt};

use cam_recorder_model::CameraName;

/// The right of the camera process to fill one slot once.
///
/// The recorder issues it with [`ImagePool::grant`](crate::ImagePool::grant).
/// It is plain data for the messages between the processes. Both sides check
/// every value they receive, so any numbers may be sent.
///
/// A grant is meant for the camera process that had the pool when it was
/// issued. Every later process refuses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Grant {
    /// Which pool the slot belongs to. A changed layout gives a new pool.
    pub generation: u64,
    pub slot: u32,
    /// Counts the grants of a pool, so that a repeated message about an earlier
    /// use of the same slot is recognized.
    pub number: u64,
}

/// The message with which the camera process returns a slot to the recorder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilledSlot {
    pub grant: Grant,
    /// The cameras whose image was written completely. The slot still holds old
    /// samples for all others.
    pub cameras: BTreeSet<CameraName>,
}

/// A message from the other process that contradicts the state of the pool.
///
/// It is refused and changes nothing. The other process no longer keeps to the
/// protocol, so the caller should end it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidMessage {
    OtherGeneration {
        current: u64,
        grant: Grant,
    },
    NoSuchSlot {
        slots: u32,
        grant: Grant,
    },
    /// The slot is not granted, or this grant was used before or issued for an
    /// earlier camera process.
    NotGranted(Grant),
    /// The slot was granted before and not returned since.
    AlreadyGranted(Grant),
    UnknownCamera {
        camera: CameraName,
        grant: Grant,
    },
}

impl fmt::Display for InvalidMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Self::OtherGeneration { grant, .. }
        | Self::NoSuchSlot { grant, .. }
        | Self::NotGranted(grant)
        | Self::AlreadyGranted(grant)
        | Self::UnknownCamera { grant, .. }) = self;
        write!(
            f,
            "refused message about image slot {} of pool {} with grant {}: ",
            grant.slot, grant.generation, grant.number
        )?;
        match self {
            Self::OtherGeneration { current, .. } => write!(f, "the current pool is {current}"),
            Self::NoSuchSlot { slots, .. } => write!(f, "the pool has {slots} slots"),
            Self::NotGranted(_) => f.write_str("the slot is not held under this grant"),
            Self::AlreadyGranted(_) => f.write_str("the slot is already held"),
            Self::UnknownCamera { camera, .. } => {
                write!(f, "the pool has no images of {camera}")
            }
        }
    }
}

impl Error for InvalidMessage {}
