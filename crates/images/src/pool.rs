use std::{
    collections::BTreeSet,
    error::Error,
    fmt, io,
    num::NonZeroU32,
    ops::Range,
    os::fd::OwnedFd,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering, fence},
    },
};

use cam_recorder_model::CameraName;

use crate::{
    grant::{FilledSlot, Grant, InvalidMessage},
    layout::{ImageShape, PAGE_BYTES, SlotLayout, TooLarge},
    ledger::{Ledger, Usage},
    mapping::{self, Mapping},
    samples,
};

/// The recorder's side of the image slots.
///
/// The memory belongs to the recorder, so accepted images outlive the camera
/// process. The recorder decides about every slot and only reads images.
///
/// Dropping the pool ends one generation. Leases keep their images, and the
/// memory is freed after the last of them.
#[derive(Debug)]
pub struct ImagePool {
    shared: Arc<Shared>,
    pages: PageResidence,
}

#[derive(Debug)]
struct Shared {
    generation: u64,
    slots: u32,
    layout: SlotLayout,
    memory: OwnedFd,
    mapping: Mapping,
    ledger: Mutex<Ledger>,
}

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
    /// Every pool of this process has a generation of its own.
    pub fn allocate(
        layout: SlotLayout,
        slots: NonZeroU32,
        available_bytes: u64,
    ) -> Result<Self, AllocateError> {
        static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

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
        let memory = mapping::create_memory(bytes).map_err(failed)?;
        let mapping = Mapping::new(&memory, bytes).map_err(failed)?;
        let pages = match mapping.lock() {
            Ok(()) => PageResidence::Locked,
            Err(_) => PageResidence::Present,
        };
        let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            shared: Arc::new(Shared {
                generation,
                slots,
                layout,
                memory,
                mapping,
                ledger: Mutex::new(Ledger::new(generation, slots)),
            }),
            pages,
        })
    }

    pub fn generation(&self) -> u64 {
        self.shared.generation
    }

    pub fn slots(&self) -> u32 {
        self.shared.slots
    }

    pub fn layout(&self) -> &SlotLayout {
        &self.shared.layout
    }

    /// The memory this pool occupies.
    pub fn bytes(&self) -> u64 {
        u64::from(self.shared.slots) * self.shared.layout.slot_bytes() as u64
    }

    pub fn page_residence(&self) -> PageResidence {
        self.pages
    }

    pub(crate) fn memory(&self) -> &OwnedFd {
        &self.shared.memory
    }

    /// Lets the camera process fill one more slot, if one is free.
    ///
    /// The caller has to send the grant. `None` means that leases and earlier
    /// grants hold all slots.
    pub fn grant(&self) -> Option<Grant> {
        self.shared.ledger().grant()
    }

    /// Takes over a slot that the camera process says it has filled.
    pub fn accept(&self, filled: FilledSlot) -> Result<ImageLease, InvalidMessage> {
        let FilledSlot { grant, cameras } = filled;
        if grant.generation == self.shared.generation {
            for &camera in &cameras {
                if self.shared.layout.placement(camera).is_none() {
                    return Err(InvalidMessage::UnknownCamera { camera, grant });
                }
            }
        }
        self.shared.ledger().retain(grant)?;
        // Pairs with the fence before the camera process sends the message.
        fence(Ordering::Acquire);
        Ok(ImageLease(Arc::new(RetainedSlot {
            shared: Arc::clone(&self.shared),
            slot: grant.slot,
            cameras,
        })))
    }

    /// Takes back all slots that the camera process holds.
    ///
    /// Call this only after the process has ended, which waiting for it proves.
    /// Until then it could still write to these slots after they were granted
    /// again. Children that it forked do not have the slots.
    pub fn reclaim_granted(&self) {
        self.shared.ledger().reclaim_granted();
    }

    pub fn usage(&self) -> Usage {
        self.shared.ledger().usage()
    }

    /// Frees the memory now, or returns the pool if leases still use it.
    ///
    /// The system has the memory back once the camera process has dropped its
    /// side too.
    pub fn free(self) -> Result<(), Self> {
        let Self { shared, pages } = self;
        Arc::try_unwrap(shared)
            .map(drop)
            .map_err(|shared| Self { shared, pages })
    }
}

impl Shared {
    fn ledger(&self) -> MutexGuard<'_, Ledger> {
        // Every change of the ledger is complete before anything can panic.
        self.ledger.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Keeps the images of one group.
///
/// Clones share the images. The slot becomes free when the last one is dropped,
/// on whatever thread that happens, and never before.
#[derive(Clone, Debug)]
pub struct ImageLease(Arc<RetainedSlot>);

#[derive(Debug)]
struct RetainedSlot {
    shared: Arc<Shared>,
    slot: u32,
    cameras: BTreeSet<CameraName>,
}

impl Drop for RetainedSlot {
    fn drop(&mut self) {
        self.shared.ledger().release(self.slot);
    }
}

impl ImageLease {
    /// The image of a camera, or `None` if the group has none.
    pub fn image(&self, camera: CameraName) -> Option<Image<'_>> {
        let RetainedSlot {
            shared,
            slot,
            cameras,
        } = &*self.0;
        if !cameras.contains(&camera) {
            return None;
        }
        let placement = shared.layout.placement(camera)?;
        Some(Image {
            shape: placement.shape,
            words: shared
                .mapping
                .words(shared.layout.image_range(*slot, placement)),
        })
    }

    /// The cameras whose image is present.
    pub fn cameras(&self) -> &BTreeSet<CameraName> {
        &self.0.cameras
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
