use std::{
    error::Error,
    fmt, fs, io,
    num::NonZeroU32,
    path::{Path, PathBuf},
};

use cam_recorder_images::{AllocateError, FreeError, ImagePool, SlotLayout};
use rustix::{
    fs::{StatVfs, StatVfsMountFlags},
    process::{Resource, getrlimit},
};

/// The measurements that a session depends on.
pub trait System {
    /// Memory that programs can get without swapping.
    fn available_memory_bytes(&self) -> io::Result<u64>;

    /// Space for this user on the file system of an existing directory. It is an
    /// error if nothing can be written there.
    fn free_disk_bytes(&self, directory: &Path) -> io::Result<u64>;
}

/// Asks Linux for memory available to this process within visible service
/// and address space limits.
#[derive(Clone, Copy, Debug, Default)]
pub struct ThisMachine;

impl System for ThisMachine {
    fn available_memory_bytes(&self) -> io::Result<u64> {
        let host = available_memory(&fs::read_to_string("/proc/meminfo")?).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "/proc/meminfo has no usable MemAvailable entry",
            )
        })?;
        crate::limits::recording_memory(host)
    }

    fn free_disk_bytes(&self, directory: &Path) -> io::Result<u64> {
        usable_disk_bytes(&rustix::fs::statvfs(directory)?)
    }
}

/// The largest file that this process may write, or nothing without such a limit.
/// `ulimit -f` and services set one.
pub fn file_size_limit() -> Option<u64> {
    getrlimit(Resource::Fsize).current
}

fn usable_disk_bytes(space: &StatVfs) -> io::Result<u64> {
    if space.f_flag.contains(StatVfsMountFlags::RDONLY) {
        // Zero would be reported as a full disk.
        return Err(io::Error::new(
            io::ErrorKind::ReadOnlyFilesystem,
            "the file system is mounted read-only",
        ));
    }
    Ok(space.f_bavail.saturating_mul(space.f_frsize))
}

fn available_memory(meminfo: &str) -> Option<u64> {
    let entry = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kib: u64 = entry.trim().strip_suffix("kB")?.trim_end().parse().ok()?;
    kib.checked_mul(1024)
}

/// What the machine can provide for a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Available {
    pub memory_bytes: u64,
    pub disk_bytes: u64,
}

impl Available {
    /// `directory` must exist. For a recording directory that is not created
    /// yet, use its nearest existing parent.
    pub fn measure(system: &impl System, directory: &Path) -> Result<Self, MeasureError> {
        Ok(Self {
            memory_bytes: Self::measure_memory(system)?,
            disk_bytes: Self::measure_disk(system, directory)?,
        })
    }

    /// The memory alone, for a report that has a use for one of the two.
    pub fn measure_memory(system: &impl System) -> Result<u64, MeasureError> {
        system
            .available_memory_bytes()
            .map_err(MeasureError::Memory)
    }

    /// The disk space alone. `directory` must exist.
    pub fn measure_disk(system: &impl System, directory: &Path) -> Result<u64, MeasureError> {
        system
            .free_disk_bytes(directory)
            .map_err(|source| MeasureError::Disk {
                directory: directory.to_owned(),
                source,
            })
    }

    /// What the machine could provide if `pool` were freed.
    ///
    /// This is the question to ask while the cameras run, because the budget of
    /// the changed or unchanged session contains a pool as well. It does not
    /// matter whether images are in use at this time. [`replace_pool`] frees the
    /// memory after the cameras have stopped, and it measures again.
    ///
    /// The memory is what the system has available now, plus the pages of the
    /// pool that are in memory. These are counted before and after the available
    /// memory is measured, and the lower number is used. The result is an
    /// estimate: pages of the pool that are swapped in or out in the meantime can
    /// make it wrong by their size, in either direction. Other programs change
    /// the available memory at any time, too.
    pub fn measure_as_if_freed(
        system: &impl System,
        directory: &Path,
        pool: &ImagePool,
    ) -> Result<Self, MeasureError> {
        // The available memory already contains the pages that are swapped out.
        let resident_bytes = || pool.resident_bytes().map_err(MeasureError::Pool);
        let before = resident_bytes()?;
        let now = Self::measure(system, directory)?;
        let pool_bytes = before.min(resident_bytes()?);
        Ok(Self {
            memory_bytes: now.memory_bytes.saturating_add(pool_bytes),
            ..now
        })
    }
}

/// Frees `old` and allocates a pool with another layout.
///
/// Before this call
/// 1. the cameras must have stopped,
/// 2. the camera process must have confirmed that it dropped its side of the old
///    pool, or have ended and its socket must be closed, and
/// 3. the recorder must have [accepted](ImagePool::accept) all messages that the
///    process sent before that. The new pool refuses them, although the process
///    did nothing wrong, and their images are lost.
///
/// While images are in use, nothing is freed and the old pool comes back in
/// [`ReplaceError::ImagesInUse`]. The caller can try again when the images are
/// released. If the system does not take the memory back, the old pool comes back
/// in [`ReplaceError::NotFreed`], and no other pool is allocated.
///
/// To continue with an old pool that came back, the caller calls
/// [`ImagePool::reclaim_granted`], which the second condition allows, then
/// [`ImagePool::send_to`], and then issues new grants. After any other error the
/// old pool is gone.
pub fn replace_pool(
    system: &impl System,
    old: ImagePool,
    layout: SlotLayout,
    slots: NonZeroU32,
) -> Result<ImagePool, ReplaceError> {
    old.free().map_err(|error| match error {
        FreeError::ImagesInUse(old) => ReplaceError::ImagesInUse(old),
        FreeError::System { .. } => ReplaceError::NotFreed(error),
    })?;
    let available_bytes = system
        .available_memory_bytes()
        .map_err(|error| ReplaceError::Measure(MeasureError::Memory(error)))?;
    ImagePool::allocate(layout, slots, available_bytes).map_err(ReplaceError::Allocate)
}

/// There is no pool with the new layout.
#[derive(Debug)]
pub enum ReplaceError {
    /// The old pool, which still holds images that somebody uses. See
    /// [`replace_pool`] for how to use it again.
    ImagesInUse(ImagePool),
    /// Contains the old pool, whose memory the system did not take back.
    NotFreed(FreeError),
    Measure(MeasureError),
    Allocate(AllocateError),
}

impl fmt::Display for ReplaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ImagesInUse(_) => f.write_str(
                "cannot replace retained image storage while old images remain leased; \
                 release retained views and retry Apply",
            ),
            Self::NotFreed(error) => error.fmt(f),
            Self::Measure(error) => error.fmt(f),
            Self::Allocate(error) => error.fmt(f),
        }
    }
}

impl Error for ReplaceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        // The messages already contain the ones of the errors themselves.
        match self {
            Self::ImagesInUse(_) => None,
            Self::NotFreed(error) => error.source(),
            Self::Measure(error) => error.source(),
            Self::Allocate(error) => error.source(),
        }
    }
}

/// The system did not say how much memory or disk space there is.
#[derive(Debug)]
pub enum MeasureError {
    Memory(io::Error),
    Disk {
        directory: PathBuf,
        source: io::Error,
    },
    Pool(io::Error),
}

impl fmt::Display for MeasureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory(_) => f.write_str("Cannot measure available memory"),
            Self::Pool(_) => f.write_str("Cannot measure the memory of the image pool"),
            Self::Disk { directory, .. } => write!(
                f,
                "Cannot measure free disk space at {}",
                directory.display()
            ),
        }
    }
}

impl Error for MeasureError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        let (Self::Memory(source) | Self::Disk { source, .. } | Self::Pool(source)) = self;
        Some(source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn available_memory_is_read_in_bytes() {
        let meminfo = "MemTotal:       131561640 kB\n\
                       MemFree:         2048 kB\n\
                       MemAvailable:    7340033 kB\n";
        assert_eq!(available_memory(meminfo), Some(7_516_193_792));
        for unusable in [
            "MemFree: 2048 kB\n",
            "MemAvailable: 12\n",
            "MemAvailable: many kB\n",
            "MemAvailable: 18446744073709551615 kB\n",
        ] {
            assert_eq!(available_memory(unusable), None, "{unusable}");
        }
    }

    #[test]
    fn free_blocks_of_a_read_only_file_system_are_not_usable() {
        let mut space = rustix::fs::statvfs("/proc").unwrap();
        (space.f_bavail, space.f_frsize) = (3, 4096);
        space.f_flag = StatVfsMountFlags::NOSUID;
        assert_eq!(usable_disk_bytes(&space).unwrap(), 12_288);
        space.f_flag |= StatVfsMountFlags::RDONLY;
        let error = usable_disk_bytes(&space).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ReadOnlyFilesystem);
    }

    /// Some systems run programs from squashfs images, which are read-only. On
    /// others this checks nothing. Other mounts are left alone, because one
    /// whose server is gone would block the test.
    #[test]
    fn squashfs_images_of_this_machine_are_refused() {
        let mounts = fs::read_to_string("/proc/self/mounts").unwrap();
        for mount in mounts.lines() {
            let mut fields = mount.split(' ').skip(1);
            let directory = Path::new(fields.next().unwrap());
            // Some mounts are for other users only.
            if fields.next() != Some("squashfs") || rustix::fs::statvfs(directory).is_err() {
                continue;
            }
            let error = ThisMachine.free_disk_bytes(directory).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::ReadOnlyFilesystem);
        }
    }

    #[test]
    fn this_machine_answers() {
        // A service at its limit can legitimately report zero.
        ThisMachine.available_memory_bytes().unwrap();
        // The root file system may be read-only.
        if let Err(error) = ThisMachine.free_disk_bytes(Path::new("/")) {
            assert_eq!(error.kind(), io::ErrorKind::ReadOnlyFilesystem);
        }

        let missing = Path::new("/no/such/directory");
        let error = Available::measure(&ThisMachine, missing).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Cannot measure free disk space at /no/such/directory"
        );
    }
}
