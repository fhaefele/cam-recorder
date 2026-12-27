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
const PAUSE: Duration = Duration::from_millis(10);
/// So often in a row the board has to look free, because others open and close it at any
/// moment.
const FREE_LOOKS: usize = 10;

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
    // Whoever opens the board during a look makes one opening seem to count more.
    let mut one = u64::MAX;
    loop {
        match look() {
            Look::Clear { users, added } => {
                one = one.min(added);
                if users <= one {
                    free += 1;
                } else if waited > PATIENCE {
                    return false;
                } else {
                    free = 0;
                }
            }
            // The last other one may just have left.
            Look::Unclear if waited > 2 * PATIENCE => return false,
            Look::Unclear => free = 0,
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
    /// The count, and what one more opening added to it.
    Clear { users: u64, added: u64 },
    /// The count changed in the meantime, or could not be read.
    Unclear,
}

/// How much one opening counts depends on the driver, so this opens the device once more
/// for a moment.
fn look<T>(count: impl Fn() -> io::Result<u64>, open: impl FnOnce() -> io::Result<T>) -> Look {
    let counts = || -> io::Result<_> {
        let before = count()?;
        let again = open()?;
        let with_it = count()?;
        drop(again);
        Ok((before, with_it, count()?))
    };
    match counts() {
        Ok((users, with_it, after)) if users == after && with_it > users => Look::Clear {
            users,
            added: with_it - users,
        },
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
    fn a_look_tells_the_count_and_the_share_of_one_opening() {
        let clear = |users, added| Look::Clear { users, added };
        assert_eq!(look_at([2, 4, 2]), clear(2, 2));
        assert_eq!(look_at([3, 4, 3]), clear(3, 1));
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

    const FREE: Look = Look::Clear { users: 2, added: 2 };
    const SHARED: Look = Look::Clear { users: 4, added: 2 };
    const LAST: u32 = FREE_LOOKS as u32 - 1;

    #[test]
    fn a_board_is_free_after_several_looks_in_a_row() {
        assert_eq!(decide(&[], FREE), (true, LAST * PAUSE));
        // One opening counts once with another driver.
        let once = Look::Clear { users: 1, added: 1 };
        assert!(decide(&[], once).0);
        for in_between in [SHARED, Look::Unclear] {
            let looks = [FREE, FREE, in_between];
            assert_eq!(decide(&looks, FREE), (true, (3 + LAST) * PAUSE));
            assert!(
                !decide(&looks, SHARED).0,
                "some looks by chance are not enough"
            );
        }
        // Whoever leaves at the last moment is not in the way.
        let mut looks = vec![SHARED; 51];
        looks.push(Look::Unclear);
        assert!(decide(&looks, FREE).0);
        assert_eq!(decide(&[], SHARED), (false, PATIENCE + PAUSE));
        assert_eq!(decide(&[], Look::Unclear), (false, 2 * PATIENCE + PAUSE));
    }

    /// Another one that opens the board during a look and closes it before the end.
    #[test]
    fn one_that_comes_and_goes_cannot_hide_another_one() {
        let hidden = Look::Clear { users: 4, added: 4 };
        assert!(!decide(&[SHARED], hidden).0);
        assert!(!decide(&[hidden; FREE_LOOKS - 1], SHARED).0);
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
