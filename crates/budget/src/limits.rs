//! Remaining resources under Linux process and service limits.

use rustix::process;
use std::{
    fs, io,
    path::{Component, Path},
};

/// Check task limits for this user and the service that runs the recorder.
pub fn require_free_tasks(needed: u64) -> io::Result<()> {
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

/// Host availability, service allowance and free address space each bound
/// the same allocation. Their current usage has already been deducted.
pub(crate) fn recording_memory(host: u64) -> io::Result<u64> {
    let groups = fs::read_to_string("/proc/thread-self/cgroup")?;
    memory_after_limits(host, address_space()?, &groups, Path::new("/sys/fs/cgroup"))
}

/// Remaining virtual address space, or None without a process limit.
pub fn address_space() -> io::Result<Option<u64>> {
    let Some(limit) = process::getrlimit(process::Resource::As).current else {
        return Ok(None);
    };
    remaining_address_space(limit, &fs::read_to_string("/proc/self/status")?).map(Some)
}

fn remaining_address_space(limit: u64, status: &str) -> io::Result<u64> {
    let used = status
        .lines()
        .find_map(|line| line.strip_prefix("VmSize:"))
        .and_then(|size| size.trim().strip_suffix("kB"))
        .ok_or(io::ErrorKind::InvalidData)?;
    let used = number(used)?
        .checked_mul(1024)
        .ok_or(io::ErrorKind::InvalidData)?;
    Ok(limit.saturating_sub(used))
}

fn memory_after_limits(
    host: u64,
    address: Option<u64>,
    groups: &str,
    root: &Path,
) -> io::Result<u64> {
    let mut least = host.min(address.unwrap_or(u64::MAX));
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
    // On a hybrid system a controller assigned to v1 cannot also be
    // active in v2. Its service directory may exist only on the v1 mount.
    let controls = |list: &str| list.split(',').any(|controller| controller == name);
    let legacy = groups
        .lines()
        .any(|line| line.split(':').nth(1).is_some_and(controls));
    for line in groups.lines() {
        let mut fields = line.splitn(3, ':');
        let id = fields.next();
        let controllers = fields.next().ok_or(io::ErrorKind::InvalidData)?;
        let unified = id == Some("0") && controllers.is_empty();
        let base = if unified && !legacy {
            root.to_owned()
        } else if controls(controllers) {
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
        let measure = |groups| memory_after_limits(u64::MAX, None, groups, root.path());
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
        for (host, address, expected) in [(400, 500, 300), (400, 200, 200), (150, 200, 150)] {
            assert_eq!(
                memory_after_limits(host, Some(address), groups, root.path()).unwrap(),
                expected
            );
        }
        fs::write(slice.join("memory.current"), "bad\n").unwrap();
        assert!(measure(groups).is_err());
        assert!(measure("0::/../other").is_err());
        assert!(measure("").is_err());

        let legacy = root.path().join("memory/app");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("memory.limit_in_bytes"), "1000\n").unwrap();
        fs::write(legacy.join("memory.usage_in_bytes"), "1001\n").unwrap();
        assert_eq!(measure("2:memory:/app").unwrap(), 0);
        assert_eq!(measure("0::/other/service\n2:memory:/app").unwrap(), 0);
    }

    #[test]
    fn recording_reserves_no_address_space_for_optional_threads() {
        let status = "VmSize: 1024 kB\nVmRSS: 512 kB\n";
        assert_eq!(
            remaining_address_space(1 << 30, status).unwrap(),
            (1 << 30) - (1 << 20)
        );
        assert_eq!(remaining_address_space(1 << 19, status).unwrap(), 0);
        assert!(remaining_address_space(1 << 30, "VmRSS: 512 kB").is_err());
        assert!(remaining_address_space(1 << 30, "VmSize: 18446744073709551615 kB").is_err());
    }
}
