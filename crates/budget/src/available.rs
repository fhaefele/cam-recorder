use std::{
    error::Error,
    fmt, fs, io,
    path::{Path, PathBuf},
};

use cam_recorder_images::ImagePool;

/// The measurements that a session depends on.
pub trait System {
    /// Memory that programs can get without swapping.
    fn available_memory_bytes(&self) -> io::Result<u64>;

    /// Space for this user on the file system of an existing directory.
    fn free_disk_bytes(&self, directory: &Path) -> io::Result<u64>;
}

/// Asks the Linux system this program runs on.
///
/// It does not know about memory limits of a container or service.
#[derive(Clone, Copy, Debug, Default)]
pub struct ThisMachine;

impl System for ThisMachine {
    fn available_memory_bytes(&self) -> io::Result<u64> {
        available_memory(&fs::read_to_string("/proc/meminfo")?).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "/proc/meminfo has no usable MemAvailable entry",
            )
        })
    }

    fn free_disk_bytes(&self, directory: &Path) -> io::Result<u64> {
        let space = rustix::fs::statvfs(directory)?;
        Ok(space.f_bavail.saturating_mul(space.f_frsize))
    }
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
            memory_bytes: system
                .available_memory_bytes()
                .map_err(MeasureError::Memory)?,
            disk_bytes: system
                .free_disk_bytes(directory)
                .map_err(|source| MeasureError::Disk {
                    directory: directory.to_owned(),
                    source,
                })?,
        })
    }

    /// Adds the memory of a pool that the session keeps using.
    ///
    /// The measurement no longer contains it, but the budget does.
    pub fn with_kept_pool(self, pool: &ImagePool) -> Self {
        Self {
            memory_bytes: self.memory_bytes.saturating_add(pool.bytes()),
            ..self
        }
    }

    /// Adds the memory of a pool that is freed before the session gets another.
    ///
    /// A single lease keeps the whole pool in memory, so a pool with retained
    /// slots adds nothing. The camera process has to drop its side as well.
    pub fn with_replaced_pool(self, pool: &ImagePool) -> Self {
        if pool.usage().retained == 0 {
            self.with_kept_pool(pool)
        } else {
            self
        }
    }
}

/// The system did not say how much memory or disk space it has.
#[derive(Debug)]
pub enum MeasureError {
    Memory(io::Error),
    Disk {
        directory: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for MeasureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory(_) => f.write_str("Cannot measure available memory"),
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
        let (Self::Memory(source) | Self::Disk { source, .. }) = self;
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
    fn this_machine_answers() {
        assert!(ThisMachine.available_memory_bytes().unwrap() > 0);
        assert!(ThisMachine.free_disk_bytes(Path::new("/")).is_ok());

        let missing = Path::new("/no/such/directory");
        let error = Available::measure(&ThisMachine, missing).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Cannot measure free disk space at /no/such/directory"
        );
    }
}
