//! Keeps the preview within its share of the recorder's resources.

use rustix::{process, time};
use std::{
    fs, io,
    path::{Component, Path},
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

/// At this point the writer threads exist, but each writer still has to spawn
/// compression and verification helpers. They run in separate stages. The
/// recorder assigns at most eight helpers total, or one per writer if more.
/// Reserve another 32 tasks for capture (four readers and three copy helpers),
/// the keyboard, replacement and cleanup processes, their guards and supervision.
pub(crate) fn check_tasks(writers: u64, player: bool) -> Result<(), String> {
    // The Player renders on a web worker. Opening one recording also
    // starts one reader with a larger stack and needs one file descriptor.
    let preview = cam_recorder_web::Server::MAX_THREADS as u64 + 1 + u64::from(player);
    let needed = writers.max(8).saturating_add(preview + 32);
    let measure = || -> io::Result<()> {
        if let Some(limit) = process::getrlimit(process::Resource::Nproc).current {
            // NPROC counts threads for the real user. The denominator in loadavg
            // counts all users, a conservative upper bound even with hidden PIDs.
            let load = fs::read_to_string("/proc/loadavg")?;
            let (_, tasks) = load
                .split_whitespace()
                .nth(3)
                .and_then(|field| field.split_once('/'))
                .ok_or(io::ErrorKind::InvalidData)?;
            require_tasks(needed, limit, number(tasks)?, "process limit")?;
        }
        let groups = fs::read_to_string("/proc/thread-self/cgroup")?;
        check_groups(&groups, Path::new("/sys/fs/cgroup"), needed)
    };
    measure()
        .map_err(|error| format!("cannot ensure enough tasks for preview and recording: {error}"))
}

fn number(text: &str) -> io::Result<u64> {
    text.trim()
        .parse()
        .map_err(|_| io::ErrorKind::InvalidData.into())
}

fn require_tasks(needed: u64, limit: u64, used: u64, resource: &str) -> io::Result<()> {
    if limit.saturating_sub(used) < needed {
        return Err(io::Error::other(format!(
            "need {needed} free tasks under the {resource} of {limit}"
        )));
    }
    Ok(())
}

fn check_groups(groups: &str, root: &Path, needed: u64) -> io::Result<()> {
    visit_groups(groups, root, "pids", |directory, _| {
        if let Some((limit, used)) = usage(directory, "pids.max", "pids.current")? {
            require_tasks(needed, limit, used, "cgroup task limit")?;
        }
        Ok(())
    })
}

/// How much memory the session with preview can use under process and
/// service limits. Check before allocating the pool or starting workers.
/// The caller also checks available RAM on the host.
pub fn memory_headroom() -> io::Result<u64> {
    let groups = fs::read_to_string("/proc/thread-self/cgroup")?;
    let memory = group_memory(&groups, Path::new("/sys/fs/cgroup"))?;
    let Some(limit) = process::getrlimit(process::Resource::As).current else {
        return Ok(memory);
    };
    let status = fs::read_to_string("/proc/self/status")?;
    let stack = match std::env::var("RUST_MIN_STACK") {
        Ok(stack) => number(&stack)?,
        Err(std::env::VarError::NotPresent) => 0,
        Err(_) => return Err(io::ErrorKind::InvalidData.into()),
    };
    Ok(memory.min(address_space(limit, &status, stack)?))
}

fn address_space(limit: u64, status: &str, stack: u64) -> io::Result<u64> {
    let used = status
        .lines()
        .find_map(|line| line.strip_prefix("VmSize:"))
        .and_then(|size| size.trim().strip_suffix("kB"))
        .ok_or(io::ErrorKind::InvalidData)?;
    let used = number(used)?
        .checked_mul(1024)
        .ok_or(io::ErrorKind::InvalidData)?;
    // A listener, its clients, the image worker and both startup threads.
    // Besides the stack allow for thread-local data, guard pages and an
    // allocator arena, including temporary space to align its mapping.
    let threads = cam_recorder_web::Server::MAX_THREADS as u64 + 3;
    let per_thread = stack.max(8 << 20).saturating_add(128 << 20);
    Ok(limit
        .saturating_sub(used)
        .saturating_sub(threads.saturating_mul(per_thread)))
}

fn group_memory(groups: &str, root: &Path) -> io::Result<u64> {
    let mut least = u64::MAX;
    visit_groups(groups, root, "memory", |directory, unified| {
        let limits: &[(&str, &str)] = if unified {
            &[
                ("memory.max", "memory.current"),
                ("memory.high", "memory.current"),
            ]
        } else {
            &[("memory.limit_in_bytes", "memory.usage_in_bytes")]
        };
        for &(name, current) in limits {
            if let Some((limit, used)) = usage(directory, name, current)? {
                // Even cache pages count until the kernel reclaims them.
                least = least.min(limit.saturating_sub(used));
            }
        }
        Ok(())
    })?;
    Ok(least)
}

fn usage(directory: &Path, limit: &str, current: &str) -> io::Result<Option<(u64, u64)>> {
    let limit = match fs::read_to_string(directory.join(limit)) {
        Ok(limit) if limit.trim() == "max" => return Ok(None),
        Ok(limit) => number(&limit)?,
        // A controller can be disabled for part of the hierarchy.
        Err(error) if error.kind() == io::ErrorKind::NotFound && directory.is_dir() => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let used = number(&fs::read_to_string(directory.join(current))?)?;
    Ok(Some((limit, used)))
}

/// A service may have no limit but be in a slice with little room left.
fn visit_groups(
    groups: &str,
    root: &Path,
    name: &str,
    mut visit: impl FnMut(&Path, bool) -> io::Result<()>,
) -> io::Result<()> {
    if groups.is_empty() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    for line in groups.lines() {
        let mut fields = line.splitn(3, ':');
        let id = fields.next();
        let controllers = fields.next().ok_or(io::ErrorKind::InvalidData)?;
        let unified = id == Some("0") && controllers.is_empty();
        let base = if unified {
            root.to_owned()
        } else if controllers.split(',').any(|controller| controller == name) {
            root.join(name)
        } else {
            continue;
        };
        let path = fields
            .next()
            .and_then(|path| path.strip_prefix('/'))
            .ok_or(io::ErrorKind::InvalidData)?;
        let path = Path::new(path);
        if !path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        for group in path.ancestors() {
            visit(&base.join(group), unified)?;
        }
    }
    Ok(())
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
    fn both_process_and_parent_cgroup_limits_leave_room_for_recording() {
        assert!(require_tasks(80, 100, 20, "process limit").is_ok());
        assert!(require_tasks(80, 100, 21, "process limit").is_err());
        let root = tempfile::tempdir().unwrap();
        for (directory, groups) in [
            ("slice", "0::/slice/session"),
            ("pids/slice", "2:pids:/slice/session"),
        ] {
            let slice = root.path().join(directory);
            let session = slice.join("session");
            fs::create_dir_all(&session).unwrap();
            fs::write(session.join("pids.max"), "max\n").unwrap();
            fs::write(slice.join("pids.max"), "100\n").unwrap();
            fs::write(slice.join("pids.current"), "21\n").unwrap();
            let error = check_groups(groups, root.path(), 80).unwrap_err();
            assert!(error.to_string().contains("cgroup task limit"));
            check_groups(groups, root.path(), 79).unwrap();
            fs::write(slice.join("pids.current"), "unknown").unwrap();
            assert!(check_groups(groups, root.path(), 79).is_err());
        }
    }

    #[test]
    fn service_and_parent_memory_limits_count_usage_and_throttling() {
        let root = tempfile::tempdir().unwrap();
        let measure = |groups| group_memory(groups, root.path());
        let slice = root.path().join("slice");
        let service = slice.join("service");
        fs::create_dir_all(&service).unwrap();
        let groups = "0::/slice/service";
        fs::write(service.join("memory.max"), "max\n").unwrap();
        fs::write(service.join("memory.high"), "900\n").unwrap();
        fs::write(service.join("memory.current"), "200\n").unwrap();
        assert_eq!(measure(groups).unwrap(), 700);
        fs::write(slice.join("memory.max"), "1100\n").unwrap();
        assert!(measure(groups).is_err());
        fs::write(slice.join("memory.current"), "800\n").unwrap();
        assert_eq!(measure(groups).unwrap(), 300);
        fs::write(slice.join("memory.current"), "bad\n").unwrap();
        assert!(measure(groups).is_err());
        assert!(measure("0::/../other").is_err());
        assert!(measure("").is_err());

        let legacy = root.path().join("memory/app");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("memory.limit_in_bytes"), "1000\n").unwrap();
        fs::write(legacy.join("memory.usage_in_bytes"), "1001\n").unwrap();
        assert_eq!(measure("2:memory:/app").unwrap(), 0);
    }

    #[test]
    fn a_virtual_memory_limit_must_also_cover_preview_threads() {
        let status = "VmSize: 1024 kB\nVmRSS: 512 kB\n";
        let limit = 16_u64 << 30;
        let headroom = address_space(limit, status, 0).unwrap();
        let threads = cam_recorder_web::Server::MAX_THREADS as u64 + 3;
        assert_eq!(headroom, limit - (1 << 20) - threads * (136 << 20));
        assert_eq!(
            address_space(limit, status, 32 << 20).unwrap(),
            headroom - threads * (24 << 20)
        );
        assert_eq!(address_space(1 << 30, status, 0).unwrap(), 0);
        assert_eq!(address_space(limit, status, u64::MAX).unwrap(), 0);
        assert!(address_space(limit, "VmRSS: 512 kB", 0).is_err());
        assert!(address_space(limit, "VmSize: 18446744073709551615 kB", 0).is_err());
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
