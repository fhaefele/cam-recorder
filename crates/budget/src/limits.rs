//! Remaining resources under Linux process and service limits.

use rustix::process;
use std::{
    fs, io,
    path::{Component, Path, PathBuf},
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
    check_groups(&Groups::read()?, needed)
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

fn check_groups(groups: &Groups, needed: u64) -> io::Result<()> {
    groups.visit("pids", |directory, _| {
        if let Some((limit, used)) = usage(directory, "pids.max", "pids.current")? {
            require_tasks(needed, limit, used, "cgroup task limit")?;
        }
        Ok(())
    })
}

/// Host availability, service allowance and free address space each bound
/// the same allocation. Their current usage has already been deducted.
pub(crate) fn recording_memory(host: u64) -> io::Result<u64> {
    memory_after_limits(host, address_space()?, &Groups::read()?)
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

fn memory_after_limits(host: u64, address: Option<u64>, groups: &Groups) -> io::Result<u64> {
    let mut least = host.min(address.unwrap_or(u64::MAX));
    groups.visit("memory", |directory, unified| {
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

/// Membership and mounts must refer to the same namespaces.
struct Groups {
    membership: String,
    mounts: Vec<u8>,
}

impl Groups {
    fn read() -> io::Result<Self> {
        Ok(Self {
            membership: fs::read_to_string("/proc/thread-self/cgroup")?,
            mounts: fs::read("/proc/thread-self/mountinfo")?,
        })
    }

    /// The service may have no limit but be in a slice with little room left.
    fn visit(
        &self,
        name: &str,
        mut visit: impl FnMut(&Path, bool) -> io::Result<()>,
    ) -> io::Result<()> {
        if self.membership.is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut group = None;
        for line in self.membership.lines() {
            let mut fields = line.splitn(3, ':');
            let id = fields.next();
            let controllers = fields.next().ok_or(io::ErrorKind::InvalidData)?;
            let path = fields.next().ok_or(io::ErrorKind::InvalidData)?;
            // A controller assigned to v1 cannot also be active in v2.
            if controllers.split(',').any(|controller| controller == name) {
                group = Some((path, false));
                break;
            }
            if id == Some("0") && controllers.is_empty() {
                group = Some((path, true));
            }
        }
        let Some((path, unified)) = group else {
            return Ok(());
        };
        let path = Path::new(path);
        if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let (base, relative) = self.mount(path, name, unified)?;
        for ancestor in relative.ancestors() {
            visit(&base.join(ancestor), unified)?;
        }
        Ok(())
    }

    /// The mount can expose a subtree of the hierarchy. Prefer the view
    /// that also exposes the most ancestors if there are several mounts.
    fn mount<'a>(
        &self,
        path: &'a Path,
        name: &str,
        unified: bool,
    ) -> io::Result<(PathBuf, &'a Path)> {
        let mut best: Option<(PathBuf, &Path)> = None;
        for line in self.mounts.split(|&byte| byte == b'\n') {
            // An unrelated mount need not even have a UTF-8 path.
            let Ok(line) = std::str::from_utf8(line) else {
                continue;
            };
            let Some((before, after)) = line.split_once(" - ") else {
                continue;
            };
            let mut fields = after.split_ascii_whitespace();
            let kind = fields.next();
            if unified {
                if kind != Some("cgroup2") {
                    continue;
                }
            } else if kind != Some("cgroup")
                || !fields
                    .nth(1)
                    .is_some_and(|options| options.split(',').any(|option| option == name))
            {
                continue;
            }
            // The fourth and fifth fields precede any optional mount tags.
            let mut fields = before.split_ascii_whitespace().skip(3);
            let root = mount_path(fields.next())?;
            let point = mount_path(fields.next())?;
            if let Ok(relative) = path.strip_prefix(root)
                && best.as_ref().is_none_or(|(_, previous)| {
                    relative.components().count() > previous.components().count()
                })
            {
                best = Some((point, relative));
            }
        }
        best.ok_or_else(|| io::Error::other(format!("no visible mount covers the {name} cgroup")))
    }
}

/// mountinfo escapes whitespace and backslashes as octal sequences.
fn mount_path(field: Option<&str>) -> io::Result<PathBuf> {
    let path = field
        .ok_or(io::ErrorKind::InvalidData)?
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\");
    let path = PathBuf::from(path);
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn groups(root: &Path, membership: &str) -> Groups {
        let root = root.display();
        let mounts = format!(
            "10 1 0:11 / {root} rw - cgroup2 cgroup rw\n\
             11 1 0:12 / {root}/memory rw - cgroup cgroup rw,memory\n\
             12 1 0:13 / {root}/pids rw - cgroup cgroup rw,pids\n"
        );
        Groups {
            membership: membership.into(),
            mounts: mounts.into_bytes(),
        }
    }

    #[test]
    fn both_process_and_parent_cgroup_limits_leave_room_for_recording() {
        assert!(require_tasks(80, 100, 20, "process limit").is_ok());
        assert!(require_tasks(80, 100, 21, "process limit").is_err());
        let root = tempfile::tempdir().unwrap();
        for (directory, membership) in [
            ("slice", "0::/slice/session"),
            ("pids/slice", "2:pids:/slice/session"),
        ] {
            let groups = groups(root.path(), membership);
            let slice = root.path().join(directory);
            let session = slice.join("session");
            fs::create_dir_all(&session).unwrap();
            fs::write(session.join("pids.max"), "max\n").unwrap();
            fs::write(slice.join("pids.max"), "100\n").unwrap();
            fs::write(slice.join("pids.current"), "21\n").unwrap();
            let error = check_groups(&groups, 80).unwrap_err();
            assert!(error.to_string().contains("cgroup task limit"));
            check_groups(&groups, 79).unwrap();
            fs::write(slice.join("pids.current"), "unknown").unwrap();
            assert!(check_groups(&groups, 79).is_err());
        }
    }

    #[test]
    fn only_a_cgroup2_mount_can_make_unified_the_root() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path();
        let unified = base.join("unified");
        for (directory, maximum) in [(base, "800"), (unified.as_path(), "500")] {
            fs::create_dir_all(directory.join("slice/service")).unwrap();
            fs::write(directory.join("memory.max"), maximum).unwrap();
            fs::write(directory.join("memory.current"), "100").unwrap();
        }
        let base = base.display();
        let hybrid = format!(
            "10 1 0:11 / {base} rw - tmpfs tmpfs rw\n\
             11 10 0:12 / {base}/unified rw - cgroup2 cgroup rw\n\
             12 10 0:13 / {base}/pids rw - cgroup cgroup rw,pids\n"
        );
        let pure = format!("10 1 0:11 / {base} rw - cgroup2 cgroup rw\n");
        for membership in ["0::/", "0::/slice/service"] {
            let groups = Groups {
                membership: format!("3:pids:/other\n{membership}"),
                mounts: hybrid.as_bytes().to_vec(),
            };
            assert_eq!(memory_after_limits(1000, None, &groups).unwrap(), 400);
            let groups = Groups {
                membership: membership.into(),
                mounts: pure.as_bytes().to_vec(),
            };
            assert_eq!(memory_after_limits(1000, None, &groups).unwrap(), 700);
        }
    }

    #[test]
    fn a_subtree_mount_only_exposes_ancestors_up_to_its_root() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().display();
        let point = root.path().join("my groups");
        fs::create_dir_all(point.join("child")).unwrap();
        fs::write(root.path().join("memory.max"), "invalid").unwrap();
        fs::write(point.join("memory.max"), "700").unwrap();
        fs::write(point.join("memory.current"), "320").unwrap();
        let mounts = format!(
            "10 1 0:11 /my\\040slice/child {base}/other ro - cgroup2 cgroup rw\n\
             11 1 0:11 /my\\040slice {base}/my\\040groups rw shared:1 - cgroup2 cgroup rw\n"
        );
        let mut groups = Groups {
            membership: "0::/my slice/child".into(),
            mounts: mounts.into_bytes(),
        };
        assert_eq!(memory_after_limits(1000, None, &groups).unwrap(), 380);
        groups.membership = "0::/my slice sibling/child".into();
        assert!(memory_after_limits(1000, None, &groups).is_err());
    }

    #[test]
    fn service_and_parent_memory_limits_count_usage_and_throttling() {
        let root = tempfile::tempdir().unwrap();
        let measure =
            |membership| memory_after_limits(u64::MAX, None, &groups(root.path(), membership));
        let slice = root.path().join("slice");
        let service = slice.join("service");
        fs::create_dir_all(&service).unwrap();
        let membership = "0::/slice/service";
        fs::write(service.join("memory.max"), "max\n").unwrap();
        fs::write(service.join("memory.high"), "900\n").unwrap();
        fs::write(service.join("memory.current"), "200\n").unwrap();
        assert_eq!(measure(membership).unwrap(), 700);
        fs::write(slice.join("memory.max"), "1100\n").unwrap();
        assert!(measure(membership).is_err());
        fs::write(slice.join("memory.current"), "800\n").unwrap();
        assert_eq!(measure(membership).unwrap(), 300);
        for (host, address, expected) in [(400, 500, 300), (400, 200, 200), (150, 200, 150)] {
            assert_eq!(
                memory_after_limits(host, Some(address), &groups(root.path(), membership)).unwrap(),
                expected
            );
        }
        fs::write(slice.join("memory.current"), "bad\n").unwrap();
        assert!(measure(membership).is_err());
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
