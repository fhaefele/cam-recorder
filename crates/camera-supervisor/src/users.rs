//! Other programs that have the board open.
//!
//! They do not know the lock of the supervisor, and every opening stops the pulses of
//! all others. The driver counts its users for the kernel, whoever they are.

use std::{
    fs::{self, File},
    io,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    process, thread,
    time::{Duration, Instant},
};

/// A tool that only looks at the board can be gone a moment later.
const PATIENCE: Duration = Duration::from_millis(500);
const PAUSE: Duration = Duration::from_millis(50);

/// The names of other programs that have the device open. `file` is that of this
/// supervisor, whose lock keeps out all others of this recorder.
///
/// `None` if there are none, or if the driver does not tell.
pub(crate) fn others(file: &File, device: &Path) -> Option<String> {
    let count = driver_count(file)?;
    let begin = Instant::now();
    while is_shared(|| read(&count), || File::open(device)).ok()? {
        if begin.elapsed() > PATIENCE {
            return Some(names(device));
        }
        thread::sleep(PAUSE);
    }
    None
}

/// Where the kernel tells how often the driver of a device is in use.
fn driver_count(file: &File) -> Option<PathBuf> {
    let metadata = file.metadata().ok()?;
    if !metadata.file_type().is_char_device() {
        return None;
    }
    let number = metadata.rdev();
    let (major, minor) = (libc::major(number), libc::minor(number));
    let driver = format!("/sys/dev/char/{major}:{minor}/device/driver/module/refcnt");
    Some(driver.into())
}

fn read(count: &Path) -> io::Result<u64> {
    let text = fs::read_to_string(count)?;
    text.trim().parse().map_err(io::Error::other)
}

/// Whether more than one opening counts. How much one counts depends on the driver, so
/// this opens the device once more for a moment.
fn is_shared<T>(
    count: impl Fn() -> io::Result<u64>,
    open: impl FnOnce() -> io::Result<T>,
) -> io::Result<bool> {
    let before = count()?;
    let again = open()?;
    let after = count()?;
    drop(again);
    Ok(before > after.saturating_sub(before))
}

/// Only the processes of the same user can be named.
fn names(device: &Path) -> String {
    let device = device.canonicalize().unwrap_or_else(|_| device.to_owned());
    let has_it = |process: &Path| {
        let files = fs::read_dir(process.join("fd")).into_iter().flatten();
        files
            .flatten()
            .any(|file| fs::read_link(file.path()).is_ok_and(|open| open == device))
    };
    let mut names = Vec::new();
    for process in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let id = process.file_name().to_str().and_then(|id| id.parse().ok());
        let Some(id) = id.filter(|&id: &u32| id != process::id()) else {
            continue;
        };
        if has_it(&process.path()) {
            let name = fs::read_to_string(process.path().join("comm")).unwrap_or_default();
            names.push(format!("{} (process {id})", name.trim()));
        }
    }
    if names.is_empty() {
        "another program".to_owned()
    } else {
        names.join(" and ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, process::Command};

    #[test]
    fn only_a_second_user_counts() {
        // One opening counts once or twice, or the driver does not count at all.
        for each in [0, 1, 2] {
            for others in [0, 1, 2] {
                let count = Cell::new(each * (1 + others));
                let open = || {
                    count.set(count.get() + each);
                    Ok(())
                };
                let is_shared = is_shared(|| Ok(count.get()), open).unwrap();
                assert_eq!(is_shared, each > 0 && others > 0, "{each} {others}");
            }
        }
        let unknown = || Err(io::Error::other("no count"));
        assert!(is_shared(unknown, || Ok(())).is_err());
    }

    #[test]
    fn a_program_that_has_the_device_open_is_named() {
        let device = tempfile::NamedTempFile::new().unwrap();
        let begin = Instant::now();
        let is_named = |expected: &str| {
            // For a moment, a process that another test starts has all files of this one.
            while names(device.path()) != expected {
                assert!(begin.elapsed() < Duration::from_secs(20));
            }
        };
        is_named("another program");
        let input = File::open(device.path()).unwrap();
        let mut other = Command::new("sleep")
            .arg("60")
            .stdin(input)
            .spawn()
            .unwrap();
        is_named(&format!("sleep (process {})", other.id()));
        other.kill().unwrap();
        other.wait().unwrap();
    }

    #[test]
    fn a_driver_without_a_count_stops_nobody() {
        for device in ["/dev/null", "/proc/self/exe"] {
            let file = File::open(device).unwrap();
            assert_eq!(others(&file, Path::new(device)), None);
        }
    }
}
