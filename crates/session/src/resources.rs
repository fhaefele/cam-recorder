//! How much of the computer the processes of a session use.

use std::{fs, time::Duration};

use cam_recorder_events::{ProcessResources, ProcessUsage};

/// Reads what the kernel tells about these processes. One that has ended is left out.
pub(crate) fn read(processes: &[u32]) -> ProcessResources {
    let processes: Vec<_> = processes.iter().filter_map(|&id| usage(id)).collect();
    ProcessResources {
        resident_bytes: processes.iter().map(|one| one.resident_bytes).sum(),
        processes,
    }
}

fn usage(pid: u32) -> Option<ProcessUsage> {
    let read = |file: &str| fs::read_to_string(format!("/proc/{pid}/{file}")).ok();
    let stat = read("stat")?;
    // The name of the program is in brackets and can contain anything.
    let (_, facts) = stat.rsplit_once(") ")?;
    let facts: Vec<&str> = facts.split(' ').collect();
    // Linux has always told these times in hundredths of a second.
    let ticks = |index: usize| facts.get(index)?.parse::<u64>().ok();
    let cpu = Duration::from_millis(10 * (ticks(11)? + ticks(12)?));
    let status = read("status")?;
    let resident = field(&status, "VmRSS:").unwrap_or(0);
    let io = read("io").unwrap_or_default();
    Some(ProcessUsage {
        pid,
        resident_bytes: resident * 1024,
        cpu_seconds: cpu,
        read_bytes: field(&io, "read_bytes:").unwrap_or(0),
        write_bytes: field(&io, "write_bytes:").unwrap_or(0),
    })
}

fn field(text: &str, name: &str) -> Option<u64> {
    let line = text.lines().find_map(|line| line.strip_prefix(name))?;
    line.split_whitespace().next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_uses_memory_and_an_ended_one_is_left_out() {
        let own = read(&[std::process::id(), u32::MAX]);
        assert_eq!(own.processes.len(), 1);
        assert!(own.resident_bytes > 100_000);
    }
}
