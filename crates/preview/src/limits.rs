//! Keeps the preview within its share of the recorder's resources.

use rustix::{process, time};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Check just before binding, when the recorder already has its log, settings,
/// image pool and connections to the camera process. Leave room for the keyboard,
/// directory scans and the pipes and sockets of a fresh camera or cleanup process.
/// Each writer can hold the staged file, reopen it and use both a memory file and
/// an HDF5 handle for a rewrite. Allow twice that many per writer.
pub(crate) fn check_file_descriptors(writers: u64, player: bool) -> Result<(), String> {
    let Some(limit) = process::getrlimit(process::Resource::Nofile).current else {
        return Ok(());
    };
    let sockets = cam_recorder_web::Server::MAX_OPEN_SOCKETS as u64;
    let needed = (sockets + 24 + u64::from(player)).saturating_add(writers.saturating_mul(8));
    let shortage = || {
        format!(
            "preview and recording need at least {needed} free file descriptors under the open file limit of {limit}"
        )
    };
    let mut spare = limit.checked_sub(needed).ok_or_else(shortage)?;
    let unknown = |error| format!("cannot count open files for preview: {error}");
    // Count even the directory itself and inherited handles above a lowered limit.
    // Stop as soon as the remaining space would be insufficient.
    for entry in std::fs::read_dir("/proc/self/fd").map_err(unknown)? {
        entry.map_err(unknown)?;
        spare = spare.checked_sub(1).ok_or_else(shortage)?;
    }
    Ok(())
}

// The recorder starts file access, Apply checks and pool allocation only
// once Live is serving, so none of them count towards current usage yet.
const TUNING_THREADS: u64 = 3;

/// At this point the writer threads exist, but each writer still has to spawn
/// compression and verification helpers. They run in separate stages. The
/// recorder assigns at most eight helpers total, or one per writer if more.
/// Reserve another 32 tasks for capture (four readers and three copy helpers),
/// the keyboard, replacement and cleanup processes, their guards and supervision.
pub(crate) fn check_tasks(writers: u64, player: bool, tuning: bool) -> Result<(), String> {
    // The Player renders on a web worker. Opening one recording also
    // starts one reader with a larger stack and needs one file descriptor.
    let preview = cam_recorder_web::Server::MAX_THREADS as u64 + 1 + u64::from(player);
    let tuning = if tuning { TUNING_THREADS } else { 0 };
    let needed = writers.max(8).saturating_add(preview + tuning + 32);
    cam_recorder_budget::require_free_tasks(needed)
        .map_err(|error| format!("cannot ensure enough tasks for preview and recording: {error}"))
}

/// Address space left for the session after reserving the Live threads.
/// Service and host limits already apply to the entire recording budget.
pub fn memory_headroom() -> io::Result<u64> {
    let Some(available) = cam_recorder_budget::address_space()? else {
        return Ok(u64::MAX);
    };
    let stack = match std::env::var("RUST_MIN_STACK") {
        Ok(stack) => stack
            .trim()
            .parse()
            .map_err(|_| io::ErrorKind::InvalidData)?,
        Err(std::env::VarError::NotPresent) => 0,
        Err(_) => return Err(io::ErrorKind::InvalidData.into()),
    };
    Ok(with_preview_threads(available, stack))
}

fn with_preview_threads(available: u64, stack: u64) -> u64 {
    // A listener, its clients, the image worker, both startup threads and
    // tuning. Stacks and arenas can remain mapped after a thread exits.
    // Besides the stack allow for thread-local data, guard pages and an
    // allocator arena, including temporary space to align its mapping.
    let threads = cam_recorder_web::Server::MAX_THREADS as u64 + 3 + TUNING_THREADS;
    let per_thread = stack.max(8 << 20).saturating_add(128 << 20);
    available.saturating_sub(threads.saturating_mul(per_thread))
}

/// As low as possible, except for work that is only done on an idle computer.
fn preview_niceness(current: i32) -> i32 {
    current.max(15)
}

/// Gives this thread, and all that it starts, a low priority.
///
/// On Linux every thread has its own.
pub(crate) fn lower_priority() -> io::Result<()> {
    let current = process::getpriority_process(None)?;
    Ok(process::setpriority_process(
        None,
        preview_niceness(current),
    )?)
}

/// The share of one processor that this thread may use.
pub(crate) struct ProcessorShare {
    percent: u32,
}

/// Work that is being measured.
pub(crate) struct Work {
    start: Instant,
    used_before: Duration,
}

impl ProcessorShare {
    /// The work is done by one thread, so more than 100 % is the same as 100 %.
    pub(crate) fn new(percent: u8) -> Self {
        Self {
            percent: u32::from(percent).clamp(1, 100),
        }
    }

    pub(crate) fn start(&self) -> Work {
        Work {
            start: Instant::now(),
            used_before: used(),
        }
    }

    /// How long to rest after this work.
    pub(crate) fn rest(&self, work: &Work) -> Duration {
        let used = used().saturating_sub(work.used_before);
        self.rest_after(used, work.start.elapsed())
    }

    fn rest_after(&self, used: Duration, passed: Duration) -> Duration {
        (used * 100 / self.percent).saturating_sub(passed)
    }
}

/// The processor time of this thread.
fn used() -> Duration {
    let time = time::clock_gettime(time::ClockId::ThreadCPUTime);
    Duration::try_from(time).unwrap_or_default()
}

/// The memory of all pictures that are made, shown or on their way.
#[derive(Clone)]
pub(crate) struct Memory {
    used: Arc<AtomicU64>,
    limit: u64,
}

/// A file that counts until the last answer with it was sent.
pub(crate) struct Counted {
    bytes: Vec<u8>,
    memory: Memory,
    counted: u64,
}

impl Memory {
    pub(crate) fn new(limit: u64) -> Self {
        Self {
            used: Arc::default(),
            limit,
        }
    }

    /// Whether this much more would be within the limit. Only one thread adds
    /// something, so it stays true until that happens.
    pub(crate) fn has_room(&self, bytes: usize) -> bool {
        self.used() + bytes as u64 <= self.limit
    }

    pub(crate) fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    pub(crate) fn count(&self, mut bytes: Vec<u8>) -> Counted {
        bytes.shrink_to_fit();
        let counted = bytes.capacity() as u64;
        self.used.fetch_add(counted, Ordering::Relaxed);
        Counted {
            bytes,
            memory: self.clone(),
            counted,
        }
    }
}

impl AsRef<[u8]> for Counted {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.memory.used.fetch_sub(self.counted, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_virtual_memory_limit_must_also_cover_preview_threads() {
        let available = 16_u64 << 30;
        let headroom = with_preview_threads(available, 0);
        // Two startup threads, one image worker and three for tuning.
        let threads = cam_recorder_web::Server::MAX_THREADS as u64 + 2 + 1 + 3;
        assert_eq!(headroom, available - threads * (136 << 20));
        assert_eq!(
            with_preview_threads(available, 32 << 20),
            headroom - threads * (24 << 20)
        );
        assert_eq!(with_preview_threads(1 << 30, 0), 0);
        assert_eq!(with_preview_threads(available, u64::MAX), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_preview_threads_inherit_the_low_priority() {
        // The test runner itself can already have the lowest priority.
        assert_eq!(preview_niceness(0), 15);
        assert_eq!(preview_niceness(19), 19);
        let priority = || process::getpriority_process(None).unwrap();
        let recorder = priority();
        let worker = std::thread::spawn(move || {
            lower_priority().unwrap();
            let child = std::thread::spawn(priority).join().unwrap();
            (priority(), child)
        });
        let expected = recorder.max(15);
        assert_eq!(worker.join().unwrap(), (expected, expected));
        assert_eq!(priority(), recorder);
    }

    #[test]
    fn work_is_followed_by_enough_rest() {
        let ms = Duration::from_millis;
        let quarter = ProcessorShare::new(25);
        assert_eq!(quarter.rest_after(ms(10), ms(10)), ms(30));
        // Waiting for the processor counts as rest.
        assert_eq!(quarter.rest_after(ms(10), ms(25)), ms(15));
        assert_eq!(quarter.rest_after(ms(10), ms(50)), ms(0));
        assert_eq!(ProcessorShare::new(200).rest_after(ms(10), ms(10)), ms(0));
    }

    #[test]
    fn a_file_counts_until_its_last_user_is_done() {
        let memory = Memory::new(100);
        let file = Arc::new(memory.count(vec![0; 60]));
        let other = Arc::clone(&file);
        assert!(memory.has_room(40));
        assert!(!memory.has_room(41));
        drop(file);
        assert!(!memory.has_room(41));
        drop(other);
        assert!(memory.has_room(100));
    }
}
