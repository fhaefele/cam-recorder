//! What a program does with its installed version, for the tests of both programs.

use std::{
    fs::{self, File, TryLockError},
    os::fd::AsRawFd,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

/// Starts a copy of the program in a directory like that of an installed version, and
/// expects that the version is locked until the program ends.
pub fn keeps_its_version(program: &str) {
    let home = tempfile::tempdir().unwrap();
    let version = home.path().join("versions/1.0.0-aaaaaaaaaaaa-bbbbbbbbbbbb");
    fs::create_dir_all(&version).unwrap();
    fs::write(home.path().join("lock"), "").unwrap();
    let copy = version.join(Path::new(program).file_name().unwrap());
    // Not here, because a process that another test starts at the same moment would have
    // the new file open for writing, and then the system does not start it.
    let done = Command::new("cp").arg(program).arg(&copy).status().unwrap();
    assert!(done.success());

    let (output, input) = std::io::pipe().unwrap();
    // The code for a shell does not fit in, so the program waits for its reader.
    // SAFETY: The descriptor is open.
    let size = unsafe { libc::fcntl(input.as_raw_fd(), libc::F_SETPIPE_SZ, 4096) };
    assert_eq!(size, 4096);
    let mut child = Command::new(copy)
        .args(["self", "completion", "bash"])
        .stdin(Stdio::null())
        .stdout(input)
        .spawn()
        .unwrap();
    // As an installer does before it deletes a version.
    let is_kept = || {
        let directory = File::open(&version).unwrap();
        matches!(directory.try_lock(), Err(TryLockError::WouldBlock))
    };
    let end = Instant::now() + Duration::from_secs(20);
    while !is_kept() {
        assert!(Instant::now() < end, "the version is not locked");
        thread::sleep(Duration::from_millis(20));
    }
    drop(output);
    assert!(child.wait().unwrap().success());
    assert!(!is_kept());
}
