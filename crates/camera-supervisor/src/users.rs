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
const PAUSE: Duration = Duration::from_millis(20);
/// So often in a row the board has to look free, because others open and close it at any
/// moment.
const FREE_LOOKS: usize = 3;

/// The names of other programs that have the device open. `file` is that of this
/// supervisor, whose lock keeps out all others of this recorder.
///
/// `None` if there are none, or if the driver does not tell.
pub(crate) fn others(file: &File, device: &Path) -> Option<String> {
    let count = driver_count(file)?;
    // At least this supervisor would count.
    read(&count).ok().filter(|&users| users > 0)?;
    let begin = Instant::now();
    let is_free = is_free(
        || look(|| read(&count), || File::open(device)),
        || {
            thread::sleep(PAUSE);
            begin.elapsed()
        },
    );
    (!is_free).then(|| names(device))
}

/// `pause` returns the time since the beginning.
fn is_free(mut look: impl FnMut() -> Look, mut pause: impl FnMut() -> Duration) -> bool {
    let mut free = 0;
    let mut waited = Duration::ZERO;
    loop {
        match look() {
            Look::Free => free += 1,
            Look::Shared if waited > PATIENCE => return false,
            // The last other one may just have left.
            Look::Unclear if waited > 2 * PATIENCE => return false,
            Look::Shared | Look::Unclear => free = 0,
        }
        if free == FREE_LOOKS {
            return true;
        }
        waited = pause();
    }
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Look {
    Free,
    Shared,
    /// The count changed in the meantime, or could not be read.
    Unclear,
}

/// Compares the count with that of one opening. How much one counts depends on the
/// driver, so this opens the device once more for a moment.
fn look<T>(count: impl Fn() -> io::Result<u64>, open: impl FnOnce() -> io::Result<T>) -> Look {
    let counts = || -> io::Result<_> {
        let before = count()?;
        let again = open()?;
        let with_it = count()?;
        drop(again);
        Ok((before, with_it, count()?))
    };
    match counts() {
        Ok((before, with_it, after)) if before == after && with_it > before => {
            if before > with_it - before {
                Look::Shared
            } else {
                Look::Free
            }
        }
        _ => Look::Unclear,
    }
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

    /// `counts` are those before, during and after the second opening.
    fn look_at(counts: [u64; 3]) -> Look {
        let next = Cell::new(0);
        let count = || {
            next.set(next.get() + 1);
            Ok(counts[next.get() - 1])
        };
        look(count, || Ok(()))
    }

    #[test]
    fn only_a_second_user_counts() {
        // One opening counts once or twice.
        for each in [1, 2] {
            for others in [0, 1, 2] {
                let before = each * (1 + others);
                let expected = if others == 0 {
                    Look::Free
                } else {
                    Look::Shared
                };
                assert_eq!(look_at([before, before + each, before]), expected);
            }
        }
    }

    #[test]
    fn a_change_in_the_meantime_tells_nothing() {
        // Another one comes, which looks like a higher count for each, or the last leaves.
        for counts in [[4, 8, 6], [2, 6, 4], [4, 4, 2], [4, 6, 2]] {
            assert_eq!(look_at(counts), Look::Unclear, "{counts:?}");
        }
        let failed = || Err::<(), _>(io::Error::other("too many open files"));
        assert_eq!(look(|| Ok(4), failed), Look::Unclear);
        let unknown = || Err(io::Error::other("no count"));
        assert_eq!(look(unknown, || Ok(())), Look::Unclear);
    }

    /// `last` goes on forever. Returns whether the board counts as free, and the time.
    fn decide(first: &[Look], last: Look) -> (bool, Duration) {
        let mut looks = first.iter().copied().chain(std::iter::repeat(last));
        let mut waited = Duration::ZERO;
        let is_free = is_free(
            || looks.next().unwrap(),
            || {
                waited += PAUSE;
                waited
            },
        );
        (is_free, waited)
    }

    #[test]
    fn a_board_is_free_after_several_looks_in_a_row() {
        use Look::{Free, Shared, Unclear};
        assert_eq!(decide(&[], Free), (true, 2 * PAUSE));
        for in_between in [Shared, Unclear] {
            let looks = [Free, Free, in_between];
            assert_eq!(decide(&looks, Free), (true, 5 * PAUSE));
            assert!(
                !decide(&looks, Shared).0,
                "one look by chance is not enough"
            );
        }
        // Whoever leaves at the last moment is not in the way.
        let mut looks = vec![Shared; 26];
        looks.push(Unclear);
        assert!(decide(&looks, Free).0);
        assert_eq!(decide(&[], Shared), (false, PATIENCE + PAUSE));
        assert_eq!(decide(&[], Unclear), (false, 2 * PATIENCE + PAUSE));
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
