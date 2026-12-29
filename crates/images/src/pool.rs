use std::{
    collections::BTreeSet,
    error::Error,
    fmt, io,
    num::NonZeroU32,
    ops::Range,
    os::fd::OwnedFd,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, Weak,
        atomic::{AtomicU64, Ordering, fence},
    },
};

use cam_recorder_model::CameraName;

use crate::{
    grant::{FilledSlot, Grant, InvalidMessage},
    handover::{self, SendError},
    layout::{ImageShape, PAGE_BYTES, Placement, SlotLayout, TooLarge},
    ledger::{Ledger, Usage},
    mapping::{self, Mapping, Side},
    pool_id::PoolId,
    samples,
};

/// The recorder's side of the image slots.
///
/// The memory belongs to the recorder, so accepted images outlive the camera
/// process. The recorder decides about every slot and only reads images.
///
/// Leases keep their images after the pool is dropped, and the memory is freed
/// after the last of them.
#[derive(Debug)]
pub struct ImagePool {
    slots: Arc<Slots>,
    ledger: Arc<SharedLedger>,
    pages: PageResidence,
}

/// The memory of one pool. It is freed with the last reference.
#[derive(Debug)]
struct Slots {
    id: PoolId,
    count: u32,
    layout: SlotLayout,
    memory: OwnedFd,
    mapping: Mapping,
}

#[derive(Debug)]
struct SharedLedger(Mutex<Ledger>);

/// Whether the system may move images out of memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageResidence {
    /// All pages stay in memory.
    Locked,
    /// All pages were in memory after the allocation, but the limit of locked
    /// memory (`ulimit -l`) is too low to keep them there. If memory runs
    /// short, the system may swap them out and delay the capture.
    Present,
}

impl ImagePool {
    /// Reserves the memory of all slots.
    ///
    /// `available_bytes` is the memory that the system can provide now. Asking
    /// for more is refused at once, because the kernel would first end other
    /// programs to satisfy the request.
    ///
    /// Every pool gets an identifier that no other pool has.
    pub fn allocate(
        layout: SlotLayout,
        slots: NonZeroU32,
        available_bytes: u64,
    ) -> Result<Self, AllocateError> {
        let page_bytes = rustix::param::page_size();
        if page_bytes != PAGE_BYTES {
            return Err(AllocateError::PageSize(page_bytes));
        }
        let slots = slots.get();
        let bytes = layout.total_bytes(slots)?;
        if bytes as u64 > available_bytes {
            return Err(AllocateError::NotEnoughMemory {
                required_bytes: bytes as u64,
                available_bytes,
            });
        }
        let failed = |source| AllocateError::System {
            bytes: bytes as u64,
            source,
        };
        let id = PoolId::random().map_err(failed)?;
        let memory = mapping::create_memory(bytes).map_err(failed)?;
        let mapping = Mapping::new(&memory, bytes, Side::Recorder).map_err(failed)?;
        let pages = match crate::phases::measure("recorder-mlock", None, || mapping.lock()) {
            Ok(()) => PageResidence::Locked,
            Err(_) => PageResidence::Present,
        };
        Ok(Self {
            slots: Arc::new(Slots {
                id,
                count: slots,
                layout,
                memory,
                mapping,
            }),
            ledger: Arc::new(SharedLedger(Mutex::new(Ledger::new(id, slots)))),
            pages,
        })
    }

    pub fn id(&self) -> PoolId {
        self.slots.id
    }

    pub fn slots(&self) -> u32 {
        self.slots.count
    }

    pub fn layout(&self) -> &SlotLayout {
        &self.slots.layout
    }

    /// The size of all slots.
    pub fn bytes(&self) -> u64 {
        u64::from(self.slots.count) * self.slots.layout.slot_bytes() as u64
    }

    /// The part of the pool that is in memory now.
    ///
    /// It is less than [`Self::bytes`] only if the system has swapped pages out,
    /// which it cannot do to a [locked](PageResidence::Locked) pool. Freeing the
    /// pool makes this much memory available.
    pub fn resident_bytes(&self) -> io::Result<u64> {
        Ok(self.slots.mapping.resident_bytes()? as u64)
    }

    pub fn page_residence(&self) -> PageResidence {
        self.pages
    }

    pub(crate) fn memory(&self) -> &OwnedFd {
        &self.slots.memory
    }

    /// Makes every earlier handover outdated and returns the number of the new
    /// one.
    pub(crate) fn start_handover(&self) -> Result<u64, SendError> {
        let mut ledger = self.ledger.lock();
        let number = ledger
            .start_handover()
            .map_err(|granted| SendError::SlotsGranted { granted })?;
        handover::announce(&self.slots.memory, number)?;
        Ok(number)
    }

    /// Lets the camera process fill one more slot, if one is free.
    ///
    /// The caller has to send the grant. `None` means that leases and earlier
    /// grants hold all slots.
    #[must_use = "the slot stays granted, even if no camera process gets the grant"]
    pub fn grant(&self) -> Option<Grant> {
        self.ledger.lock().grant().map(Grant::new)
    }

    /// Takes over a slot that the camera process has filled.
    pub fn accept(&self, filled: FilledSlot) -> Result<ImageLease, InvalidMessage> {
        let (grant, cameras) = filled.into_parts();
        if grant.pool == self.slots.id {
            for &camera in &cameras {
                if self.slots.layout.placement(camera).is_none() {
                    return Err(InvalidMessage::UnknownCamera { camera, grant });
                }
            }
        }
        self.ledger.lock().retain(grant)?;
        // Pairs with the fence before the camera process sends the message, if
        // the channel uses atomic values.
        fence(Ordering::Acquire);
        Ok(ImageLease(Arc::new(RetainedSlot {
            slots: Arc::clone(&self.slots),
            cameras,
            entry: LedgerEntry {
                ledger: Arc::clone(&self.ledger),
                slot: grant.slot,
            },
        })))
    }

    /// Takes back all slots that the camera process holds.
    ///
    /// Call this only when the process can no longer write to the slots:
    ///
    /// - after it has ended, which waiting for it proves, or
    /// - after it has confirmed that it dropped its
    ///   [`CameraPool`](crate::CameraPool). It may continue to run and get this
    ///   pool or another one.
    ///
    /// Before that it could still write to slots that were granted again.
    /// Children that it forked do not have the slots.
    ///
    /// First [accept](Self::accept) every message that the process sent before
    /// its end or its confirmation. Those groups are complete, but after this
    /// call their messages are refused.
    ///
    /// To use this pool again, grant no slot until [`send_to`](Self::send_to) has
    /// returned.
    pub fn reclaim_granted(&self) {
        self.ledger.lock().reclaim_granted();
    }

    pub fn usage(&self) -> Usage {
        self.ledger.lock().usage()
    }

    /// Frees the memory now, or returns the unchanged pool if that fails.
    ///
    /// Leases prevent it until [`Self::usage`] shows no retained slot. The system
    /// has the memory back once the camera process has dropped its side too. A
    /// handover that nobody read also holds the memory until its socket is
    /// closed, so close the sockets of ended camera processes first. A pool that
    /// is dropped instead does not report a failure.
    pub fn free(self) -> Result<(), FreeError> {
        let Self {
            slots,
            ledger,
            pages,
        } = self;
        let pool = |slots| Self {
            slots,
            ledger,
            pages,
        };
        let slots = match Arc::try_unwrap(slots) {
            Ok(slots) => slots,
            Err(slots) => return Err(FreeError::ImagesInUse(pool(slots))),
        };
        let Slots {
            id,
            count,
            layout,
            memory,
            mapping,
        } = slots;
        mapping
            .unmap()
            .map_err(|(mapping, source)| FreeError::System {
                pool: pool(Arc::new(Slots {
                    id,
                    count,
                    layout,
                    memory,
                    mapping,
                })),
                source,
            })
    }
}

/// The memory of a pool is still in use. The pool works as before.
#[derive(Debug)]
pub enum FreeError {
    /// Leases keep images of the pool.
    ImagesInUse(ImagePool),
    /// The system did not take the memory back.
    System { pool: ImagePool, source: io::Error },
}

impl fmt::Display for FreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ImagesInUse(_) => f.write_str("images of the pool are still in use"),
            Self::System { pool, .. } => {
                write!(f, "cannot free {} B of image memory", pool.bytes())
            }
        }
    }
}

impl Error for FreeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ImagesInUse(_) => None,
            Self::System { source, .. } => Some(source),
        }
    }
}

impl SharedLedger {
    fn lock(&self) -> MutexGuard<'_, Ledger> {
        // Every change of the ledger is complete before anything can panic.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Keeps the images of one group.
///
/// Clones share the images. The slot becomes free when the last one is dropped,
/// on whatever thread that happens, and never before.
#[derive(Clone, Debug)]
pub struct ImageLease(Arc<RetainedSlot>);

/// Distinguishes a repeated offer of the same group from a later use of the
/// same slot. Keeps neither the images, their slot nor the pool alive.
#[derive(Debug)]
pub struct LeaseIdentity(Weak<RetainedSlot>);

impl PartialEq for LeaseIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

impl Eq for LeaseIdentity {}

struct RetainedSlot {
    slots: Arc<Slots>,
    cameras: BTreeSet<CameraName>,
    /// Dropped last, so that a slot counts as retained for as long as the
    /// memory is in use.
    entry: LedgerEntry,
}

/// Returns the slot to the ledger when it is dropped.
#[derive(Debug)]
struct LedgerEntry {
    ledger: Arc<SharedLedger>,
    slot: u32,
}

impl Drop for LedgerEntry {
    fn drop(&mut self) {
        self.ledger.lock().release(self.slot);
    }
}

impl fmt::Debug for RetainedSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RetainedSlot")
            .field("pool", &self.slots.id)
            .field("slot", &self.entry.slot)
            .field("cameras", &self.cameras)
            .finish()
    }
}

impl RetainedSlot {
    /// Where the image of a camera is, or `None` if the group has none.
    fn placement(&self, camera: CameraName) -> Option<Placement> {
        self.cameras
            .contains(&camera)
            .then(|| self.slots.layout.placement(camera))?
    }

    fn image(&self, placement: Placement) -> Image<'_> {
        let range = self.slots.layout.image_range(self.entry.slot, placement);
        Image {
            shape: placement.shape,
            words: self.slots.mapping.words(range),
        }
    }
}

impl ImageLease {
    /// Compares equal for all clones of this group without retaining a slot.
    pub fn identity(&self) -> LeaseIdentity {
        LeaseIdentity(Arc::downgrade(&self.0))
    }

    /// The image of a camera, or `None` if the group has none.
    pub fn image(&self, camera: CameraName) -> Option<Image<'_>> {
        Some(self.0.image(self.0.placement(camera)?))
    }

    /// A handle for the image of one camera, or `None` if the group has none.
    pub fn camera_image(&self, camera: CameraName) -> Option<CameraImage> {
        Some(CameraImage {
            camera,
            placement: self.0.placement(camera)?,
            slot: Arc::clone(&self.0),
        })
    }

    /// The cameras whose image is present.
    pub fn cameras(&self) -> &BTreeSet<CameraName> {
        &self.0.cameras
    }
}

/// Keeps the image of one camera.
///
/// It keeps the whole group in memory, as every [`ImageLease`] does. The slot
/// becomes free when all leases and handles of the group are dropped.
#[derive(Clone, Debug)]
pub struct CameraImage {
    camera: CameraName,
    placement: Placement,
    slot: Arc<RetainedSlot>,
}

impl CameraImage {
    pub fn camera(&self) -> CameraName {
        self.camera
    }

    pub fn shape(&self) -> ImageShape {
        self.placement.shape
    }

    pub fn image(&self) -> Image<'_> {
        self.slot.image(self.placement)
    }
}

/// One image in shared memory.
///
/// Samples can only be copied out. A caller that checks, compresses and stores
/// one copy cannot be misled if the memory changes in between.
#[derive(Clone, Copy, Debug)]
pub struct Image<'a> {
    shape: ImageShape,
    words: &'a [AtomicU64],
}

impl Image<'_> {
    pub fn shape(&self) -> ImageShape {
        self.shape
    }

    /// Copies whole rows. Samples of two bytes are little-endian.
    ///
    /// Panics if the image does not have these rows or if `target` does not
    /// have their size, as [`slice::copy_from_slice`] does.
    pub fn copy_rows(&self, rows: Range<usize>, target: &mut [u8]) {
        assert!(
            rows.start <= rows.end && rows.end <= self.shape.height(),
            "rows {rows:?} of an image with {} rows",
            self.shape.height()
        );
        let row_bytes = self.shape.row_bytes();
        assert_eq!(target.len(), rows.len() * row_bytes, "size of the target");
        samples::load(self.words, rows.start * row_bytes, target);
    }
}

/// The memory for images could not be reserved.
#[derive(Debug)]
pub enum AllocateError {
    NotEnoughMemory {
        required_bytes: u64,
        available_bytes: u64,
    },
    TooLarge(TooLarge),
    /// The system uses memory pages of an unsupported size.
    PageSize(usize),
    System {
        bytes: u64,
        source: io::Error,
    },
}

impl From<TooLarge> for AllocateError {
    fn from(error: TooLarge) -> Self {
        Self::TooLarge(error)
    }
}

impl fmt::Display for AllocateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotEnoughMemory {
                required_bytes,
                available_bytes,
            } => write!(
                f,
                "cannot reserve image memory \
                 ({required_bytes} B required, {available_bytes} B available)"
            ),
            Self::TooLarge(error) => write!(f, "cannot reserve image memory: {error}"),
            Self::PageSize(bytes) => write!(
                f,
                "cannot reserve image memory: \
                 the system has pages of {bytes} B instead of {PAGE_BYTES} B"
            ),
            Self::System { bytes, .. } => write!(f, "cannot reserve {bytes} B of image memory"),
        }
    }
}

impl Error for AllocateError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::System { source, .. } => Some(source),
            Self::NotEnoughMemory { .. } | Self::TooLarge(_) | Self::PageSize(_) => None,
        }
    }
}
