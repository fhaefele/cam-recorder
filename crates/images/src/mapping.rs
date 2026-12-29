use std::{
    io,
    mem::ManuallyDrop,
    ops::Range,
    os::fd::{AsFd, OwnedFd},
    ptr::{self, NonNull},
    sync::atomic::AtomicU64,
    thread,
};

use rustix::{
    fs::{self, MemfdFlags, SealFlags},
    io::Errno,
    mm::{self, Advice, MapFlags, MprotectFlags, ProtFlags},
};

use crate::{layout::PAGE_BYTES, samples::WORD_BYTES};

/// The kernel clears new pages with a few gigabytes per second and thread.
const RESERVING_THREADS: usize = 4;

/// Creates shared memory that neither process can resize.
///
/// Without the seals the other process could shorten it, and the next access
/// would end the recorder with a bus error.
pub fn create_memory(bytes: usize) -> io::Result<OwnedFd> {
    let memory = fs::memfd_create(
        "cam-recorder-images",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING | MemfdFlags::NOEXEC_SEAL,
    )?;
    fs::ftruncate(&memory, bytes as u64)?;
    fs::fcntl_add_seals(&memory, FIXED_SIZE | SealFlags::SEAL)?;
    Ok(memory)
}

const FIXED_SIZE: SealFlags = SealFlags::GROW.union(SealFlags::SHRINK);

/// Whether `memory` has exactly this size and keeps it.
pub fn has_fixed_size(memory: impl AsFd, bytes: usize) -> io::Result<bool> {
    let sealed = match fs::fcntl_get_seals(&memory) {
        Ok(seals) => seals.contains(FIXED_SIZE),
        // Files of other kinds cannot be sealed.
        Err(Errno::INVAL) => false,
        Err(error) => return Err(error.into()),
    };
    Ok(sealed && u64::try_from(fs::fstat(&memory)?.st_size) == Ok(bytes as u64))
}

/// Shared memory in the address space of this process.
///
/// All pages are present and read-only from the start. Only
/// [`Mapping::allow_writes`] ever changes that.
#[derive(Debug)]
pub struct Mapping {
    start: NonNull<AtomicU64>,
    bytes: usize,
    side: Side,
}

/// The process that maps the memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// Never writes.
    Recorder,
    Camera,
}

// SAFETY: The mapping belongs to the value, not to the thread that made it.
unsafe impl Send for Mapping {}
// SAFETY: Shared access is limited to atomic words and to system calls that may
// be made from any thread.
unsafe impl Sync for Mapping {}

impl Mapping {
    /// Maps `bytes` bytes of `memory`, which must have a size fixed by seals.
    ///
    /// Missing pages are reserved, and running out of memory is an error here
    /// instead of a signal later.
    pub fn new(memory: impl AsFd, bytes: usize, side: Side) -> io::Result<Self> {
        if !has_fixed_size(&memory, bytes)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the shared memory does not have the agreed fixed size",
            ));
        }
        // SAFETY: The kernel chooses an unused address range.
        let start = unsafe {
            mm::mmap(
                ptr::null_mut(),
                bytes,
                ProtFlags::READ,
                MapFlags::SHARED,
                memory,
                0,
            )
        }?;
        let mapping = Self {
            start: NonNull::new(start.cast()).ok_or(io::ErrorKind::OutOfMemory)?,
            bytes,
            side,
        };
        // A crash report with all images takes many seconds and gigabytes, and
        // the recorder has to wait for it before it can start another camera
        // process.
        mapping.advise(Advice::LinuxDontDump)?;
        // A forked child would otherwise keep write access to an open slot after
        // this process has ended and the slot has been granted again.
        mapping.advise(Advice::LinuxDontFork)?;
        let phase = match side {
            Side::Recorder => "recorder-populate",
            Side::Camera => "helper-populate",
        };
        crate::phases::measure(phase, None, || mapping.reserve_pages())?;
        Ok(mapping)
    }

    /// Says how the system should treat the whole mapping.
    fn advise(&self, advice: Advice) -> io::Result<()> {
        // SAFETY: The range is the mapping. The advice used here changes neither
        // its content nor its access.
        Ok(unsafe { mm::madvise(self.start.as_ptr().cast(), self.bytes, advice) }?)
    }

    fn reserve_pages(&self) -> io::Result<()> {
        let pages = self.bytes.div_ceil(PAGE_BYTES);
        let share = pages.div_ceil(RESERVING_THREADS) * PAGE_BYTES;
        thread::scope(|scope| {
            let threads = (0..self.bytes)
                .step_by(share)
                .map(|from| {
                    let part = from..self.bytes.min(from + share);
                    thread::Builder::new().spawn_scoped(scope, move || self.reserve_part(part))
                })
                .collect::<io::Result<Vec<_>>>()?;
            threads.into_iter().try_for_each(|thread| {
                thread
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
        })
    }

    fn reserve_part(&self, part: Range<usize>) -> io::Result<()> {
        // A single call for a large part can hold up other changes to the
        // helper's address space while the camera worker configures the board.
        // Leave the recorder's initial reservation unchanged.
        let chunk = match self.side {
            Side::Camera => 2048 * PAGE_BYTES,
            Side::Recorder => part.len(),
        };
        for from in (part.start..part.end).step_by(chunk) {
            self.populate(from..part.end.min(from.saturating_add(chunk)))?;
        }
        Ok(())
    }

    fn populate(&self, part: Range<usize>) -> io::Result<()> {
        let start = self.address(&part);
        loop {
            // Populating for writing would need a writable mapping, and stray
            // writes could then reach images that the recorder keeps.
            // SAFETY: The range is inside the mapping. Populating it changes no
            // content.
            let result = unsafe { mm::madvise(start, part.len(), Advice::LinuxPopulateRead) };
            match result {
                Err(Errno::INTR | Errno::AGAIN) => {}
                result => return Ok(result?),
            }
        }
    }

    /// Keeps all pages from being swapped out, for every process that maps them.
    pub fn lock(&self) -> io::Result<()> {
        // SAFETY: The range is the mapping. Locking changes no content.
        Ok(unsafe { mm::mlock(self.start.as_ptr().cast(), self.bytes) }?)
    }

    /// How many bytes are in memory now and not swapped out.
    ///
    /// The kernel answers for the shared memory itself, not only for this
    /// process, but only to its owner. That is the process that created it.
    pub fn resident_bytes(&self) -> io::Result<usize> {
        const PAGES_AT_ONCE: usize = 1 << 16;
        let mut states = vec![0; PAGES_AT_ONCE.min(self.bytes.div_ceil(PAGE_BYTES))];
        let mut resident_pages = 0;
        for from in (0..self.bytes).step_by(PAGES_AT_ONCE * PAGE_BYTES) {
            let part = from..self.bytes.min(from + PAGES_AT_ONCE * PAGE_BYTES);
            let states = &mut states[..part.len().div_ceil(PAGE_BYTES)];
            // SAFETY: The range is inside the mapping, and `states` has one byte
            // for each of its pages.
            let result =
                unsafe { libc::mincore(self.address(&part), part.len(), states.as_mut_ptr()) };
            if result != 0 {
                return Err(io::Error::last_os_error());
            }
            resident_pages += states.iter().filter(|&state| state & 1 != 0).count();
        }
        Ok(resident_pages * PAGE_BYTES)
    }

    /// Allows this process to store words in the given bytes, which must be whole
    /// pages. If it fails, call [`Self::forbid_writes`], because a part of them
    /// may be writable.
    pub fn allow_writes(&self, part: Range<usize>) -> io::Result<()> {
        self.protect(part, MprotectFlags::READ | MprotectFlags::WRITE)
    }

    /// Makes the given bytes, which must be whole pages, read-only again.
    ///
    /// The system can refuse this, for example if the process has too many
    /// memory areas. The process ends then with [`WRITABLE_MEMORY_EXIT_CODE`],
    /// because it could change images that the recorder keeps.
    pub fn forbid_writes(&self, part: Range<usize>) {
        if self.protect(part, MprotectFlags::READ).is_err() {
            end_process();
        }
    }

    fn protect(&self, part: Range<usize>, access: MprotectFlags) -> io::Result<()> {
        // SAFETY: The range is inside the mapping, which stays readable. Stores
        // without permission end the process and cannot change memory.
        Ok(unsafe { mm::mprotect(self.address(&part), part.len(), access) }?)
    }

    /// The words in the given bytes, which must start and end on a word.
    ///
    /// Store only where [`Self::allow_writes`] allows it.
    pub fn words(&self, part: Range<usize>) -> &[AtomicU64] {
        assert!(part.start.is_multiple_of(WORD_BYTES) && part.end.is_multiple_of(WORD_BYTES));
        // SAFETY: The mapping starts on a page, covers its size for as long as
        // `self` lives and can be read throughout. Its size cannot change
        // because the memory is sealed. Atomic words may be changed by others,
        // also by another process.
        let words =
            unsafe { std::slice::from_raw_parts(self.start.as_ptr(), self.bytes / WORD_BYTES) };
        &words[part.start / WORD_BYTES..part.end / WORD_BYTES]
    }

    /// Gives the address space back. If the system refuses, nothing has changed.
    pub fn unmap(self) -> Result<(), (Self, io::Error)> {
        let mapping = ManuallyDrop::new(self);
        // SAFETY: The value is not used again if this succeeds, and nothing can
        // be borrowed from it here.
        match unsafe { mapping.unmap_in_place() } {
            Ok(()) => Ok(()),
            Err(error) => Err((ManuallyDrop::into_inner(mapping), error)),
        }
    }

    /// # Safety
    ///
    /// After success, the mapping and words borrowed from it must not be used.
    unsafe fn unmap_in_place(&self) -> io::Result<()> {
        let phase = match self.side {
            Side::Recorder => "recorder-unmap",
            Side::Camera => "helper-unmap",
        };
        let timing = crate::phases::Phase::start();
        // SAFETY: The range was mapped by `new`. The caller ensures the rest.
        unsafe { mm::munmap(self.start.as_ptr().cast(), self.bytes) }?;
        // Never report from the failure path that must exit immediately.
        timing.end(phase, None, Some(true));
        Ok(())
    }

    fn address(&self, part: &Range<usize>) -> *mut std::ffi::c_void {
        assert!(part.start <= part.end && part.end <= self.bytes);
        self.start.as_ptr().wrapping_byte_add(part.start).cast()
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: Nothing uses the value after this, and words borrowed from it
        // are gone.
        let stays_mapped = unsafe { self.unmap_in_place() }.is_err();
        // The recorder relies on the end of the camera side: the memory is free
        // then, and no slot is open, also none whose writer was forgotten.
        if stays_mapped && self.side == Side::Camera {
            end_process();
        }
    }
}

/// The camera process ends with this code if the system refuses to make image
/// memory read-only again or to take it back.
///
/// The code is the only sign of the reason. Writing a message could wait for
/// whoever reads the output of the process, or for others that write to it, and
/// the recorder can take back the slots only after the process has ended.
pub const WRITABLE_MEMORY_EXIT_CODE: i32 = 71;

/// Ends all threads at once. No destructor, exit handler or signal handler runs.
fn end_process() -> ! {
    // SAFETY: This takes no pointer and does not return.
    unsafe { libc::_exit(WRITABLE_MEMORY_EXIT_CODE) }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use crate::test_support::Area;
    use std::sync::atomic::Ordering::Relaxed;

    #[test]
    fn memory_is_present_read_only_and_cannot_be_resized() {
        let bytes = 9 * PAGE_BYTES;
        let memory = create_memory(bytes).unwrap();
        let mapping = Mapping::new(&memory, bytes, Side::Camera).unwrap();
        let start = mapping.start.as_ptr() as usize;
        let resident = Area::containing(start);
        assert!(!resident.writable());
        assert_eq!(resident.resident_bytes, bytes);

        for size in [bytes / 3, 2 * bytes] {
            assert_eq!(fs::ftruncate(&memory, size as u64), Err(Errno::PERM));
        }
        assert_eq!(
            fs::fcntl_add_seals(&memory, SealFlags::FUTURE_WRITE),
            Err(Errno::PERM)
        );
    }

    #[test]
    fn pages_that_are_not_in_memory_are_not_counted() {
        // More pages than one question to the system covers.
        let bytes = ((1 << 16) + 7) * PAGE_BYTES;
        let memory = create_memory(bytes).unwrap();
        let mapping = Mapping::new(&memory, bytes, Side::Camera).unwrap();
        assert_eq!(mapping.resident_bytes().unwrap(), bytes);

        // Removed pages stand for swapped ones, which no test can enforce.
        for (from, pages) in [(3, 5), ((1 << 16) - 1, 2)] {
            let hole = fs::FallocateFlags::PUNCH_HOLE | fs::FallocateFlags::KEEP_SIZE;
            let (from, length) = (from * PAGE_BYTES, pages * PAGE_BYTES);
            fs::fallocate(&memory, hole, from as u64, length as u64).unwrap();
        }
        assert_eq!(mapping.resident_bytes().unwrap(), bytes - 7 * PAGE_BYTES);
    }

    #[test]
    fn crash_reports_leave_out_all_images() {
        let bytes = 4 * PAGE_BYTES;
        let mapping = Mapping::new(create_memory(bytes).unwrap(), bytes, Side::Camera).unwrap();
        // Opening a slot splits the area into several ones.
        mapping.allow_writes(PAGE_BYTES..2 * PAGE_BYTES).unwrap();
        let start = mapping.start.as_ptr() as usize;
        for page in 0..4 {
            assert!(Area::containing(start + page * PAGE_BYTES).has("dd"));
        }
    }

    #[test]
    fn only_the_opened_pages_can_be_written() {
        let bytes = 5 * PAGE_BYTES;
        let memory = create_memory(bytes).unwrap();
        let mapping = Mapping::new(&memory, bytes, Side::Camera).unwrap();
        let reader = Mapping::new(&memory, bytes, Side::Recorder).unwrap();
        let second = PAGE_BYTES..2 * PAGE_BYTES;
        let start = mapping.start.as_ptr() as usize;

        mapping.allow_writes(second.clone()).unwrap();
        let writable = |page| Area::containing(start + page * PAGE_BYTES).writable();
        assert_eq!([0, 1, 2].map(writable), [false, true, false]);
        mapping.words(second.clone())[3].store(0x1122, Relaxed);
        mapping.forbid_writes(second.clone());
        assert_eq!([0, 1, 2].map(writable), [false; 3]);
        assert_eq!(reader.words(second)[3].load(Relaxed), 0x1122);
    }

    #[test]
    fn memory_of_another_size_or_kind_is_refused() {
        let memory = create_memory(2 * PAGE_BYTES).unwrap();
        let unsealed = fs::memfd_create("unsealed", MemfdFlags::ALLOW_SEALING).unwrap();
        fs::ftruncate(&unsealed, 2 * PAGE_BYTES as u64).unwrap();
        let device = OwnedFd::from(std::fs::File::open("/dev/zero").unwrap());
        for (memory, bytes) in [
            (&memory, PAGE_BYTES),
            (&memory, 3 * PAGE_BYTES),
            (&unsealed, 2 * PAGE_BYTES),
            (&device, 2 * PAGE_BYTES),
        ] {
            let error = Mapping::new(memory, bytes, Side::Camera).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }
}
