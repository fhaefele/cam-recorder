use std::{array, collections::BTreeSet, error::Error, fmt};

use cam_recorder_model::CameraName;

use crate::pool_id::PoolId;

/// The right of the camera process to fill one slot once.
///
/// Only [`ImagePool::grant`](crate::ImagePool::grant) issues one, and
/// [`CameraPool::add_grant`](crate::CameraPool::add_grant) uses it up. Between
/// the processes it travels as [bytes](Self::into_bytes). It is meant for the
/// camera process that had the pool when it was issued. Every later process
/// refuses it.
///
/// There is no other way to get one, because the camera side cannot tell an
/// invented grant from a new one. It would then overwrite an image that the
/// recorder keeps. A program can pass a grant on,
///
/// ```
/// # use cam_recorder_images::Grant;
/// fn pass_on(grant: Grant) -> Grant { grant }
/// ```
///
/// but not make one from parts,
///
/// ```compile_fail
/// # use cam_recorder_images::Grant;
/// fn pass_on(grant: Grant) -> Grant { Grant { ..grant } }
/// ```
///
/// copy it,
///
/// ```compile_fail
/// # use cam_recorder_images::Grant;
/// fn pass_on(grant: Grant) -> Grant { Clone::clone(&grant) }
/// ```
///
/// or start with an empty one.
///
/// ```compile_fail
/// # use cam_recorder_images::Grant;
/// fn pass_on(_: Grant) -> Grant { Default::default() }
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct Grant(GrantId);

/// Names a grant in messages for people. It gives no right to anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GrantId {
    /// Which pool the slot belongs to. A changed layout gives a new pool.
    pub(crate) pool: PoolId,
    /// Which handover of the pool the grant was issued for.
    pub(crate) handover: u64,
    pub(crate) slot: u32,
    /// Counts the grants of a pool, so that a repeated message about an earlier
    /// use of the same slot is recognized.
    pub(crate) number: u64,
}

/// The message with which the camera process returns a slot to the recorder.
///
/// Only [`SlotWriter::finish`](crate::SlotWriter::finish) makes one. It thus
/// proves that the slot can no longer be written and that the image of every
/// camera in it was written completely. The slot still holds old samples for
/// all other cameras. [`ImagePool::accept`](crate::ImagePool::accept) uses it
/// up. A program can pass it on,
///
/// ```
/// # use cam_recorder_images::FilledSlot;
/// fn pass_on(filled: FilledSlot) -> FilledSlot { filled }
/// ```
///
/// but not make one from parts,
///
/// ```compile_fail
/// # use cam_recorder_images::FilledSlot;
/// fn pass_on(filled: FilledSlot) -> FilledSlot { FilledSlot { ..filled } }
/// ```
///
/// copy it,
///
/// ```compile_fail
/// # use cam_recorder_images::FilledSlot;
/// fn pass_on(filled: FilledSlot) -> FilledSlot { Clone::clone(&filled) }
/// ```
///
/// or start with an empty one.
///
/// ```compile_fail
/// # use cam_recorder_images::FilledSlot;
/// fn pass_on(_: FilledSlot) -> FilledSlot { Default::default() }
/// ```
///
/// # What the channel between the processes has to provide
///
/// The recorder may read the images only after everything that the camera
/// process stored before it sent this message. The channel has to establish that
/// order. A Unix socket does, and so does every channel of the standard library
/// between two threads. A queue in shared memory does so only if the recorder
/// learns of the message from an atomic value that was stored after it.
#[derive(Debug, PartialEq, Eq)]
pub struct FilledSlot {
    grant: GrantId,
    cameras: BTreeSet<CameraName>,
}

const GRANT_MARKER: [u8; 8] = *b"CRGRANT2";
const FILLED_MARKER: [u8; 8] = *b"CRFILLD2";

impl Grant {
    /// The size of an encoded grant.
    pub const BYTES: usize = GRANT_MARKER.len() + GrantId::BYTES;

    pub(crate) fn new(id: GrantId) -> Self {
        Self(id)
    }

    pub fn id(&self) -> GrantId {
        self.0
    }

    /// The message for the camera process.
    pub fn into_bytes(self) -> [u8; Self::BYTES] {
        let mut bytes = [0; Self::BYTES];
        let (marker, id) = bytes.split_at_mut(GRANT_MARKER.len());
        marker.copy_from_slice(&GRANT_MARKER);
        id.copy_from_slice(&self.0.to_bytes());
        bytes
    }

    /// Reads a grant that the recorder sent.
    ///
    /// The bytes must be those of [`Self::into_bytes`], unchanged and from the
    /// recorder that owns the pool. This refuses other messages, and the pool
    /// refuses late and repeated grants. Neither can recognize a changed slot or
    /// number, and an image that the recorder keeps could then be overwritten.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, NotThisMessage> {
        bytes
            .strip_prefix(&GRANT_MARKER)
            .and_then(|id| id.try_into().ok())
            .map(|id| Self(GrantId::from_bytes(id)))
            .ok_or(NotThisMessage {
                expected: "a grant of an image slot",
            })
    }
}

impl FilledSlot {
    /// The size of an encoded message.
    pub const BYTES: usize = FILLED_MARKER.len() + GrantId::BYTES + 1;

    pub(crate) fn new(grant: GrantId, cameras: BTreeSet<CameraName>) -> Self {
        Self { grant, cameras }
    }

    pub(crate) fn into_parts(self) -> (GrantId, BTreeSet<CameraName>) {
        (self.grant, self.cameras)
    }

    /// The grant under which the slot was filled.
    pub fn id(&self) -> GrantId {
        self.grant
    }

    /// The message for the recorder.
    pub fn into_bytes(self) -> [u8; Self::BYTES] {
        let mut bytes = [0; Self::BYTES];
        let (marker, rest) = bytes.split_at_mut(FILLED_MARKER.len());
        let (id, cameras) = rest.split_at_mut(GrantId::BYTES);
        marker.copy_from_slice(&FILLED_MARKER);
        id.copy_from_slice(&self.grant.to_bytes());
        cameras[0] = self.cameras.iter().map(|&camera| bit(camera)).sum();
        bytes
    }

    /// Reads a message that the camera process sent.
    ///
    /// The bytes must be those of [`Self::into_bytes`], unchanged and from the
    /// camera process that has the pool. This refuses other messages, and the
    /// pool refuses late and repeated ones. Neither can recognize a changed set
    /// of cameras or a message about a slot that is still being filled, and an
    /// old or unfinished image could then be recorded as a new one.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, NotThisMessage> {
        let parts = || {
            let rest = bytes.strip_prefix(&FILLED_MARKER)?;
            let (id, &[cameras]) = rest.split_first_chunk()? else {
                return None;
            };
            let known: u8 = CameraName::ALL.into_iter().map(bit).sum();
            (cameras & !known == 0).then(|| Self {
                grant: GrantId::from_bytes(id),
                cameras: CameraName::ALL
                    .into_iter()
                    .filter(|&camera| cameras & bit(camera) != 0)
                    .collect(),
            })
        };
        parts().ok_or(NotThisMessage {
            expected: "a filled image slot",
        })
    }
}

fn bit(camera: CameraName) -> u8 {
    1 << camera as u8
}

impl GrantId {
    const BYTES: usize = 16 + 8 + 4 + 8;

    fn to_bytes(self) -> [u8; Self::BYTES] {
        let mut bytes = [0; Self::BYTES];
        bytes[..16].copy_from_slice(&self.pool.to_bits().to_le_bytes());
        bytes[16..24].copy_from_slice(&self.handover.to_le_bytes());
        bytes[24..28].copy_from_slice(&self.slot.to_le_bytes());
        bytes[28..].copy_from_slice(&self.number.to_le_bytes());
        bytes
    }

    fn from_bytes(bytes: &[u8; Self::BYTES]) -> Self {
        Self {
            pool: PoolId::from_bits(u128::from_le_bytes(array::from_fn(|at| bytes[at]))),
            handover: u64::from_le_bytes(array::from_fn(|at| bytes[16 + at])),
            slot: u32::from_le_bytes(array::from_fn(|at| bytes[24 + at])),
            number: u64::from_le_bytes(array::from_fn(|at| bytes[28 + at])),
        }
    }
}

impl fmt::Display for GrantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "grant {} for image slot {} of pool {} in handover {}",
            self.number, self.slot, self.pool, self.handover
        )
    }
}

/// The bytes are not a message of the expected kind and version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotThisMessage {
    expected: &'static str,
}

impl fmt::Display for NotThisMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the message is not {}", self.expected)
    }
}

impl Error for NotThisMessage {}

/// A message from the other process that contradicts the state of the pool.
///
/// It is refused and changes nothing. The other process no longer keeps to the
/// protocol, so the caller should end it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidMessage {
    OtherPool {
        current: PoolId,
        grant: GrantId,
    },
    NoSuchSlot {
        slots: u32,
        grant: GrantId,
    },
    /// The slot is not granted, or this grant was used before or issued for
    /// another camera process.
    NotGranted(GrantId),
    /// The slot was granted before and not returned since.
    AlreadyGranted(GrantId),
    UnknownCamera {
        camera: CameraName,
        grant: GrantId,
    },
}

impl fmt::Display for InvalidMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Self::OtherPool { grant, .. }
        | Self::NoSuchSlot { grant, .. }
        | Self::NotGranted(grant)
        | Self::AlreadyGranted(grant)
        | Self::UnknownCamera { grant, .. }) = self;
        write!(f, "refused message about {grant}: ")?;
        match self {
            Self::OtherPool { current, .. } => write!(f, "the current pool is {current}"),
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

#[cfg(test)]
mod tests {
    use super::*;
    use CameraName::{Camera1, Camera4};

    const ID: GrantId = GrantId {
        pool: PoolId::from_bits(0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10),
        handover: 0x3132_3334_3536_3738,
        slot: 0x1112_1314,
        number: 0x2122_2324_2526_2728,
    };

    #[test]
    fn messages_arrive_unchanged() {
        let grant = Grant::from_bytes(&Grant(ID).into_bytes()).unwrap();
        assert_eq!(grant.id(), ID);
        for cameras in [vec![], vec![Camera1, Camera4], CameraName::ALL.to_vec()] {
            let filled = || FilledSlot::new(ID, cameras.iter().copied().collect());
            assert_eq!(FilledSlot::from_bytes(&filled().into_bytes()), Ok(filled()));
        }
    }

    #[test]
    fn other_messages_are_refused() {
        let grant = Grant(ID).into_bytes();
        let filled = FilledSlot::new(ID, [Camera1].into()).into_bytes();
        assert_eq!(
            Grant::from_bytes(&filled).unwrap_err().to_string(),
            "the message is not a grant of an image slot"
        );
        assert_eq!(
            FilledSlot::from_bytes(&grant).unwrap_err().to_string(),
            "the message is not a filled image slot"
        );
        // As long as a filled slot, but still a grant.
        let longer = [&grant[..], &[1]].concat();
        for bytes in [&grant[1..], &grant[..grant.len() - 1], &longer, &[]] {
            assert!(Grant::from_bytes(bytes).is_err());
            assert!(FilledSlot::from_bytes(bytes).is_err());
        }
        let mut fifth_camera = filled;
        fifth_camera[FilledSlot::BYTES - 1] |= 1 << 4;
        assert!(FilledSlot::from_bytes(&fifth_camera).is_err());
        assert!(FilledSlot::from_bytes(&filled[..filled.len() - 1]).is_err());
    }
}
