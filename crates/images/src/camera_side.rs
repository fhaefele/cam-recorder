use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    error::Error,
    fmt, io,
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering, fence},
    },
};

use cam_recorder_model::CameraName;

use crate::{
    grant::{FilledSlot, Grant, GrantId, InvalidMessage},
    handover::PoolDescription,
    layout::{ImageShape, MAX_PARTS, SlotLayout},
    mapping::Mapping,
    pool_id::PoolId,
    samples::{self, WORD_BYTES},
};

/// The camera process's side of the image slots.
///
/// It is made from what [`ImagePool::send_to`](crate::ImagePool::send_to)
/// sends. All slots are read-only in this process except those being filled, so
/// a stray write of the camera SDK ends this process instead of changing an
/// image that the recorder keeps.
#[derive(Debug)]
pub struct CameraPool {
    id: PoolId,
    slots: u32,
    /// Grants of every other handover were not meant for this process.
    handover: u64,
    layout: SlotLayout,
    mapping: Mapping,
    grants: Mutex<Grants>,
}

#[derive(Debug)]
struct Grants {
    waiting: VecDeque<GrantId>,
    slots: Vec<SlotGrants>,
}

#[derive(Clone, Copy, Debug, Default)]
struct SlotGrants {
    /// The slot waits or is being filled.
    held: bool,
    /// The number of the latest grant. Grants of different slots may arrive in
    /// any order, but those of one slot follow each other.
    last_number: u64,
}

impl CameraPool {
    pub(crate) fn new(description: PoolDescription, mapping: Mapping) -> Self {
        let PoolDescription {
            id,
            slots,
            handover,
            layout,
        } = description;
        Self {
            id,
            slots,
            handover,
            layout,
            mapping,
            grants: Mutex::new(Grants {
                waiting: VecDeque::with_capacity(slots as usize),
                slots: vec![SlotGrants::default(); slots as usize],
            }),
        }
    }

    pub fn id(&self) -> PoolId {
        self.id
    }

    pub fn slots(&self) -> u32 {
        self.slots
    }

    pub fn layout(&self) -> &SlotLayout {
        &self.layout
    }

    /// Adds a slot that the recorder allows this process to fill.
    ///
    /// Grants may arrive in another order than they were issued. A grant
    /// from before or after the handover to this process is refused, and so is a
    /// repeated one.
    pub fn add_grant(&self, grant: Grant) -> Result<(), InvalidMessage> {
        let grant = grant.id();
        if grant.pool != self.id {
            return Err(InvalidMessage::OtherPool {
                current: self.id,
                grant,
            });
        }
        let mut grants = self.grants();
        let slot = grants
            .slots
            .get_mut(grant.slot as usize)
            .ok_or(InvalidMessage::NoSuchSlot {
                slots: self.slots,
                grant,
            })?;
        if slot.held {
            return Err(InvalidMessage::AlreadyGranted(grant));
        }
        if grant.handover != self.handover || grant.number <= slot.last_number {
            return Err(InvalidMessage::NotGranted(grant));
        }
        *slot = SlotGrants {
            held: true,
            last_number: grant.number,
        };
        grants.waiting.push_back(grant);
        Ok(())
    }

    /// Opens a slot for the next group, without waiting for one.
    ///
    /// Call this before taking a group out of the buffers of the camera SDK. If
    /// there is no slot, leave the group there and try again after the next
    /// [`Self::add_grant`]. A short delay of the recorder then loses nothing. It
    /// is a fault only when the SDK reports lost images.
    pub fn begin(&self) -> Result<SlotWriter<'_>, BeginError> {
        let grant = self
            .grants()
            .waiting
            .pop_front()
            .ok_or(BeginError::NoGrantedSlot)?;
        // From here on, dropping the writer closes the slot and returns the
        // grant.
        let writer = SlotWriter {
            pool: self,
            grant,
            stored: self
                .layout
                .shapes()
                .map(|(camera, _)| (camera, AtomicU64::new(0)))
                .collect(),
            submitted: false,
        };
        self.mapping
            .allow_writes(self.layout.slot_range(grant.slot))
            .map_err(BeginError::Protection)?;
        Ok(writer)
    }

    fn grants(&self) -> MutexGuard<'_, Grants> {
        // Every change of the grants is complete before anything can panic.
        self.grants.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A slot that is being filled with the images of one group.
///
/// Dropping it without [`SlotWriter::finish`] keeps the slot for a later group.
#[derive(Debug)]
pub struct SlotWriter<'a> {
    pool: &'a CameraPool,
    grant: GrantId,
    /// One bit for each part of an image that was stored.
    stored: BTreeMap<CameraName, AtomicU64>,
    submitted: bool,
}

impl SlotWriter<'_> {
    /// One writer per camera. They may be used on different threads at once.
    pub fn images(&self) -> impl Iterator<Item = ImageWriter<'_>> {
        self.stored.keys().filter_map(|&camera| self.image(camera))
    }

    pub fn image(&self, camera: CameraName) -> Option<ImageWriter<'_>> {
        let placement = self.pool.layout.placement(camera)?;
        let range = self.pool.layout.image_range(self.grant.slot, placement);
        Some(ImageWriter {
            camera,
            shape: placement.shape,
            words: self.pool.mapping.words(range),
            stored: self.stored.get(&camera)?,
        })
    }

    /// Ends the right to write and returns the message for the recorder.
    ///
    /// Images that were not written completely are left out of the message. If
    /// the system does not end the right to write, this process ends with
    /// [`WRITABLE_MEMORY_EXIT_CODE`](crate::WRITABLE_MEMORY_EXIT_CODE), as it does
    /// when the writer is dropped.
    #[must_use = "the recorder gets the slot back only with this message"]
    pub fn finish(mut self) -> FilledSlot {
        self.close();
        self.submitted = true;
        self.pool.grants().slots[self.grant.slot as usize].held = false;
        // Pairs with the fence after the recorder receives the message, if the
        // channel uses atomic values.
        fence(Ordering::Release);
        let complete = self
            .images()
            .filter_map(|image| image.is_complete().then_some(image.camera))
            .collect::<BTreeSet<_>>();
        FilledSlot::new(self.grant, complete)
    }

    fn close(&self) {
        self.pool
            .mapping
            .forbid_writes(self.pool.layout.slot_range(self.grant.slot));
    }
}

impl Drop for SlotWriter<'_> {
    fn drop(&mut self) {
        if !self.submitted {
            self.close();
            self.pool.grants().waiting.push_front(self.grant);
        }
    }
}

/// The place for the image of one camera.
#[derive(Debug)]
pub struct ImageWriter<'a> {
    camera: CameraName,
    shape: ImageShape,
    words: &'a [AtomicU64],
    stored: &'a AtomicU64,
}

impl ImageWriter<'_> {
    pub fn camera(&self) -> CameraName {
        self.camera
    }

    pub fn shape(&self) -> ImageShape {
        self.shape
    }

    /// Copies an image as the camera delivers it.
    ///
    /// Mono10 and Mono12 samples arrive in the high bits of 16-bit
    /// little-endian words and are stored in the low bits.
    pub fn fill(&self, delivered: &[u8]) -> Result<(), WrongImageSize> {
        (0..self.shape.parts()).try_for_each(|part| self.fill_part(part, delivered))
    }

    /// Copies one of the [`ImageShape::parts`] of the image, which is complete after
    /// the last one. `delivered` is the whole image, the same one for all parts.
    pub fn fill_part(&self, part: usize, delivered: &[u8]) -> Result<(), WrongImageSize> {
        if delivered.len() != self.shape.bytes() {
            self.stored.store(0, Ordering::Relaxed);
            return Err(WrongImageSize {
                camera: self.camera,
                expected_bytes: self.shape.bytes(),
                actual_bytes: delivered.len(),
            });
        }
        let bytes = self.shape.part(part);
        if !bytes.is_empty() {
            let words = &self.words[bytes.start / WORD_BYTES..];
            samples::store(words, &delivered[bytes], self.shape.format());
            // The threads that copy have to meet before the slot is finished, so this
            // orders nothing.
            self.stored.fetch_or(1 << part, Ordering::Relaxed);
        }
        Ok(())
    }

    pub fn is_complete(&self) -> bool {
        let missing = MAX_PARTS - self.shape.parts();
        self.stored.load(Ordering::Relaxed) == u64::MAX >> missing
    }
}

/// No slot could be opened.
#[derive(Debug)]
pub enum BeginError {
    /// The recorder uses all slots or is late with its next grant.
    NoGrantedSlot,
    /// The system did not give write access to the slot.
    Protection(io::Error),
}

impl fmt::Display for BeginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoGrantedSlot => f.write_str("no granted image slot is available"),
            Self::Protection(_) => f.write_str("cannot open an image slot for writing"),
        }
    }
}

impl Error for BeginError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::NoGrantedSlot => None,
            Self::Protection(error) => Some(error),
        }
    }
}

/// A delivered image does not have the size that was agreed on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WrongImageSize {
    pub camera: CameraName,
    pub expected_bytes: usize,
    pub actual_bytes: usize,
}

impl fmt::Display for WrongImageSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} delivered an image of {} B instead of {} B",
            self.camera, self.actual_bytes, self.expected_bytes
        )
    }
}

impl Error for WrongImageSize {}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use crate::{pool::ImagePool, test_support::Area};
    use cam_recorder_model::{PixelFormat, ReadoutRegion};
    use std::{
        fs::File,
        os::{fd::AsRawFd, unix::net::UnixStream},
    };

    fn connected(slots: u32) -> (ImagePool, CameraPool) {
        let region = ReadoutRegion::new(0, 0, 300, 20).unwrap();
        let shape = ImageShape::new(region, PixelFormat::Mono8).unwrap();
        let layout = SlotLayout::new(&[(CameraName::Camera1, shape)].into()).unwrap();
        let recorder = ImagePool::allocate(layout, slots.try_into().unwrap(), 1 << 20).unwrap();
        let (sender, receiver) = UnixStream::pair().unwrap();
        recorder.send_to(&sender).unwrap();
        let pool = CameraPool::receive_from(&receiver).unwrap();
        (recorder, pool)
    }

    /// Only changed bytes can lead to such messages.
    #[test]
    fn messages_that_no_pool_could_mean_are_refused() {
        let (recorder, pool) = connected(2);
        let grant = recorder.grant().unwrap();
        let id = grant.id();
        let beyond = GrantId { slot: 2, ..id };
        let refused = Err(InvalidMessage::NoSuchSlot {
            slots: 2,
            grant: beyond,
        });
        assert_eq!(pool.add_grant(Grant::new(beyond)), refused);
        pool.add_grant(grant).unwrap();
        let _filled = pool.begin().unwrap().finish();

        let accept = |id, cameras: &[CameraName]| {
            let filled = FilledSlot::new(id, cameras.iter().copied().collect());
            recorder.accept(filled).map(drop)
        };
        assert_eq!(accept(beyond, &[]), refused);
        assert_eq!(
            accept(id, &[CameraName::Camera1, CameraName::Camera2]),
            Err(InvalidMessage::UnknownCamera {
                camera: CameraName::Camera2,
                grant: id
            })
        );
        assert_eq!(accept(id, &[CameraName::Camera1]), Ok(()));
    }

    #[test]
    fn a_forked_child_cannot_change_an_open_slot() {
        let (recorder, pool) = connected(1);
        pool.add_grant(recorder.grant().unwrap()).unwrap();
        let slot = pool.begin().unwrap();
        slot.images().next().unwrap().fill(&[0x5a; 6000]).unwrap();
        let address = pool.mapping.words(0..8).as_ptr();
        let zeros = File::open("/dev/zero").unwrap();

        // Reading into the slot fails without a signal, and thus without a crash
        // report, if the child may not write there.
        // SAFETY: The child of this threaded process only makes system calls. The
        // kernel checks the address, and the words may change at any time.
        let child = unsafe {
            let child = libc::fork();
            if child == 0 {
                let changed = libc::read(zeros.as_raw_fd(), address.cast_mut().cast(), 8);
                libc::_exit(i32::from(changed > 0));
            }
            child
        };
        assert!(child > 0);
        let mut status = -1;
        // SAFETY: `status` is valid for the call, and the child is not waited for
        // anywhere else.
        assert_eq!(unsafe { libc::waitpid(child, &raw mut status, 0) }, child);
        assert_eq!(status, 0, "the child wrote to the slot");

        let lease = recorder.accept(slot.finish()).unwrap();
        let mut row = [0; 300];
        let image = lease.image(CameraName::Camera1).unwrap();
        image.copy_rows(0..1, &mut row);
        assert_eq!(row, [0x5a; 300]);
    }

    #[test]
    fn a_slot_is_writable_only_while_it_is_filled() {
        let (recorder, pool) = connected(3);
        for _ in 0..2 {
            pool.add_grant(recorder.grant().unwrap()).unwrap();
        }
        let writable = || {
            [0, 1, 2].map(|slot| {
                let words = pool.mapping.words(pool.layout.slot_range(slot));
                Area::containing(words.as_ptr() as usize).writable()
            })
        };

        assert_eq!(writable(), [false; 3]);
        let first = pool.begin().unwrap();
        assert_eq!(writable(), [true, false, false]);
        let second = pool.begin().unwrap();
        assert_eq!(writable(), [true, true, false]);
        let _filled = first.finish();
        assert_eq!(writable(), [false, true, false]);
        drop(second);
        assert_eq!(writable(), [false; 3]);
    }
}
