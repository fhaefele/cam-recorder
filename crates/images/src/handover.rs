//! Passes a pool to the camera process as one message of a fixed size.

use std::{
    collections::BTreeMap,
    error::Error,
    fmt,
    io::{self, IoSlice, IoSliceMut, Read, Write},
    mem::MaybeUninit,
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
};

use cam_recorder_model::{CameraName, PixelFormat, ReadoutRegion};
use rustix::{
    io::retry_on_intr,
    net::{
        RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
        SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
    },
};

use crate::{
    camera_side::CameraPool,
    layout::{ImageShape, SlotLayout},
    mapping::Mapping,
    pool::ImagePool,
    pool_id::PoolId,
};

/// Marks the message and the version of its layout.
const MARKER: u64 = u64::from_le_bytes(*b"CRSLOTS3");
/// Marker, two halves of the identifier, slots and next grant number.
const POOL_FIELDS: usize = 5;
/// Format, width and height of every camera follow.
const FIELDS: usize = POOL_FIELDS + 3 * CameraName::ALL.len();
const MESSAGE_BYTES: usize = FIELDS * size_of::<u64>();

/// What a camera process has to know about a pool.
pub struct PoolDescription {
    pub id: PoolId,
    pub slots: u32,
    /// The number of the first grant that is issued after the pool was sent.
    pub next_number: u64,
    pub layout: SlotLayout,
}

impl ImagePool {
    /// Gives the camera process access to the slots.
    ///
    /// The other end has to call [`CameraPool::receive_from`] at this point of
    /// the conversation. The same pool can be sent again, to a new camera process
    /// after the previous one ended or to the same one after it confirmed that it
    /// dropped its [`CameraPool`]. This grants no slot yet.
    ///
    /// Grants issued before this call are void for the new [`CameraPool`]. It
    /// refuses them, because their slots may hold images by now. Grants issued
    /// from here on are valid, even if the pool has not arrived yet. Send them
    /// after the pool.
    ///
    /// A slot that is still granted would be lost, because the new `CameraPool`
    /// does not know about it. If there is one, nothing is sent and the call fails
    /// with [`SendError::SlotsGranted`]. [Reclaim](Self::reclaim_granted) the
    /// slots of the previous [`CameraPool`] first, and grant nothing between that
    /// call and the return of this one. Another thread that keeps granting makes
    /// every attempt fail.
    ///
    /// Only one living camera process may have the pool.
    pub fn send_to(&self, socket: &UnixStream) -> Result<(), SendError> {
        let next_number = self
            .first_number_for_new_process()
            .map_err(|granted| SendError::SlotsGranted { granted })?;
        let message = encode(&PoolDescription {
            id: self.id(),
            slots: self.slots(),
            next_number,
            layout: self.layout().clone(),
        });
        send(socket, &message, self.memory()).map_err(SendError::Io)
    }
}

fn send(
    mut socket: &UnixStream,
    message: &[u8; MESSAGE_BYTES],
    memory: &OwnedFd,
) -> io::Result<()> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut attachments = SendAncillaryBuffer::new(&mut space);
    let descriptors = [memory.as_fd()];
    if !attachments.push(SendAncillaryMessage::ScmRights(&descriptors)) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let sent = retry_on_intr(|| {
        sendmsg(
            socket,
            &[IoSlice::new(message)],
            &mut attachments,
            SendFlags::NOSIGNAL,
        )
    })?;
    socket.write_all(&message[sent..])
}

impl CameraPool {
    /// Waits for the pool that the recorder sends next on this socket.
    ///
    /// All pages are mapped when this returns, so that filling a slot does not
    /// wait for the system. A read timeout of the socket applies.
    pub fn receive_from(socket: &UnixStream) -> Result<Self, ReceiveError> {
        let mut message = [0; MESSAGE_BYTES];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut attachments = RecvAncillaryBuffer::new(&mut space);
        let received = retry_on_intr(|| {
            recvmsg(
                socket,
                &mut [IoSliceMut::new(&mut message)],
                &mut attachments,
                RecvFlags::CMSG_CLOEXEC,
            )
        })
        .map_err(io::Error::from)?
        .bytes;
        if received == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        let memory: Option<OwnedFd> = attachments
            .drain()
            .filter_map(|attachment| match attachment {
                RecvAncillaryMessage::ScmRights(descriptors) => Some(descriptors),
                _ => None,
            })
            .flatten()
            .next();
        let mut socket = socket;
        socket.read_exact(&mut message[received..])?;

        let description = decode(&message).ok_or(ReceiveError::NotAPool)?;
        let bytes = description
            .layout
            .total_bytes(description.slots)
            .map_err(|_| ReceiveError::NotAPool)?;
        let mapping = Mapping::new(memory.ok_or(ReceiveError::NotAPool)?, bytes)?;
        Ok(Self::new(description, mapping))
    }
}

fn encode(pool: &PoolDescription) -> [u8; MESSAGE_BYTES] {
    let mut fields = [0; FIELDS];
    let id = pool.id.to_bits();
    fields[..POOL_FIELDS].copy_from_slice(&[
        MARKER,
        id as u64,
        (id >> 64) as u64,
        u64::from(pool.slots),
        pool.next_number,
    ]);
    for (camera, shape) in pool.layout.shapes() {
        let at = POOL_FIELDS + 3 * camera as usize;
        fields[at..at + 3].copy_from_slice(&[
            u64::from(shape.format().significant_bits()),
            shape.width() as u64,
            shape.height() as u64,
        ]);
    }
    let mut message = [0; MESSAGE_BYTES];
    let (chunks, _) = message.as_chunks_mut();
    for (chunk, field) in chunks.iter_mut().zip(fields) {
        *chunk = field.to_le_bytes();
    }
    message
}

/// Returns nothing for a message that no recorder of this version sends.
fn decode(message: &[u8; MESSAGE_BYTES]) -> Option<PoolDescription> {
    let mut fields = [0; FIELDS];
    let (chunks, _) = message.as_chunks();
    for (field, chunk) in fields.iter_mut().zip(chunks) {
        *field = u64::from_le_bytes(*chunk);
    }
    let [marker, id_low, id_high, slots, next_number, cameras @ ..] = fields;
    if marker != MARKER {
        return None;
    }
    let mut shapes = BTreeMap::new();
    for (camera, &[bits, width, height]) in CameraName::ALL.into_iter().zip(cameras.as_chunks().0) {
        if bits == 0 {
            continue;
        }
        let format = PixelFormat::ALL
            .into_iter()
            .find(|format| u64::from(format.significant_bits()) == bits)?;
        let region = ReadoutRegion::new(0, 0, width, height).ok()?;
        shapes.insert(camera, ImageShape::new(region, format).ok()?);
    }
    Some(PoolDescription {
        id: PoolId::from_bits(u128::from(id_high) << 64 | u128::from(id_low)),
        slots: u32::try_from(slots).ok().filter(|&slots| slots > 0)?,
        next_number,
        layout: SlotLayout::new(&shapes).ok()?,
    })
}

/// The camera process did not get the pool.
#[derive(Debug)]
pub enum SendError {
    /// Slots are granted already, to an earlier camera process or too early.
    SlotsGranted {
        granted: u32,
    },
    Io(io::Error),
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SlotsGranted { granted } => write!(
                f,
                "cannot give the image slots to a camera process: \
                 {granted} of them are still granted"
            ),
            Self::Io(_) => f.write_str("cannot give the image slots to a camera process"),
        }
    }
}

impl Error for SendError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::SlotsGranted { .. } => None,
            Self::Io(error) => Some(error),
        }
    }
}

/// The recorder's pool did not arrive or cannot be used.
#[derive(Debug)]
pub enum ReceiveError {
    /// The message is something else or comes from another version.
    NotAPool,
    Io(io::Error),
}

impl From<io::Error> for ReceiveError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl fmt::Display for ReceiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAPool => f.write_str("the recorder sent no usable description of image slots"),
            Self::Io(_) => f.write_str("cannot take over the image slots of the recorder"),
        }
    }
}

impl Error for ReceiveError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::NotAPool => None,
            Self::Io(error) => Some(error),
        }
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use crate::{
        BeginError,
        grant::{Grant, GrantId},
    };
    use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, ftruncate, memfd_create};

    /// The system refuses every writable mapping of the memory in this test. If
    /// the pool arrives nevertheless, no slot was writable on the way, on
    /// whatever thread and for however short a time.
    #[test]
    fn a_pool_is_taken_over_without_write_access() {
        let region = ReadoutRegion::new(0, 0, 100, 90).unwrap();
        let shape = ImageShape::new(region, PixelFormat::Mono8).unwrap();
        let layout = SlotLayout::new(&[(CameraName::Camera2, shape)].into()).unwrap();
        let bytes = layout.total_bytes(4).unwrap();
        let memory = memfd_create("sealed", MemfdFlags::ALLOW_SEALING).unwrap();
        ftruncate(&memory, bytes as u64).unwrap();
        let seals = SealFlags::GROW | SealFlags::SHRINK | SealFlags::FUTURE_WRITE;
        fcntl_add_seals(&memory, seals).unwrap();

        let (recorder, camera) = UnixStream::pair().unwrap();
        let id = PoolId::random().unwrap();
        let description = PoolDescription {
            id,
            slots: 4,
            next_number: 1,
            layout,
        };
        send(&recorder, &encode(&description), &memory).unwrap();
        let pool = CameraPool::receive_from(&camera).unwrap();

        // Only the start of a group asks for write access.
        let grant = Grant::new(GrantId {
            pool: id,
            slot: 2,
            number: 1,
        });
        pool.add_grant(grant).unwrap();
        assert!(matches!(pool.begin(), Err(BeginError::Protection(_))));
    }
}
