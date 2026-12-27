//! A stopped process cannot finish cleanup or run its own alarm. Only a
//! verified capture or cleanup helper can receive a signal, and only through
//! the original pidfd after confirmed death of the recorder.

use std::{
    fs,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::{FileTypeExt, MetadataExt},
    },
    path::{Path, PathBuf},
    time::Duration,
};

use cam_recorder_camera_protocol::Role;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::retry_on_intr,
    process::{Pid, Signal, getppid, getsid, pidfd_send_signal},
};

use super::{Limits, ready, wait_for_exit};

pub(super) struct Camera {
    pub fd: OwnedFd,
    identity: Option<Identity>,
}

impl Camera {
    pub fn capture(fd: OwnedFd, program: &Path, recorder: &OwnedFd) -> Option<Self> {
        let identity = Identity::verify(&fd, program, Role::Serve)?;
        let status = fs::read_to_string(identity.directory().join("status")).ok()?;
        if number(&status, "PPid:")? != getppid()? || ready(recorder) || ready(&fd) {
            return None;
        }
        Some(Self {
            fd,
            identity: Some(identity),
        })
    }

    /// Only the recorder can send this pidfd. A queued notification can
    /// outlive it, so identify the cleaner by its inherited writer even
    /// when the kernel has already changed its parent.
    pub fn cleaner(fd: OwnedFd, program: &Path, barrier: &OwnedFd) -> Option<Self> {
        let identity = Identity::verify(&fd, program, Role::CleanUp)?;
        if !holds_writer(&identity.directory(), barrier) || ready(&fd) {
            return None;
        }
        Some(Self {
            fd,
            identity: Some(identity),
        })
    }

    /// A search cannot start a transfer and has no capture alarm.
    pub fn discovery(fd: OwnedFd) -> Self {
        Self { fd, identity: None }
    }

    /// The recorder is dead. Give the helper time to lower its outputs
    /// during cleanup or in response to its two-second capture alarm.
    /// A stopped helper needs to run again for that to happen.
    pub fn finish(&self) {
        let Some(identity) = &self.identity else {
            return;
        };
        if !still_running(&self.fd, Limits::default().exit) {
            return;
        }
        if identity.state(&self.fd) == Some('T') {
            let _ = pidfd_send_signal(&self.fd, Signal::CONT);
        }
        // While opening, the alarm can grant additional time. Even a
        // successful kill request is no evidence that the process exited.
        let limits = Limits::default();
        let allowance = match identity.role {
            Role::Serve => limits.open + limits.exit,
            Role::CleanUp => limits.clean_up + limits.kill,
            Role::Discover => return,
        };
        if still_running(&self.fd, allowance) && identity.state(&self.fd).is_some() {
            let _ = pidfd_send_signal(&self.fd, Signal::KILL);
        }
    }

    pub fn wait(&self) {
        wait_for_exit(&self.fd);
    }
}

fn still_running(fd: &OwnedFd, grace: Duration) -> bool {
    let mut process = [PollFd::new(fd, PollFlags::IN)];
    let Ok(timeout) = Timespec::try_from(grace) else {
        return false;
    };
    matches!(retry_on_intr(|| poll(&mut process, Some(&timeout))), Ok(0))
}

struct Identity {
    pid: Pid,
    role: Role,
    executable: (u64, u64),
}

impl Identity {
    /// An unreadable identity only permits waiting for exit.
    fn verify(fd: &OwnedFd, program: &Path, role: Role) -> Option<Self> {
        if role == Role::Discover {
            return None;
        }
        let pid = target(fd)?;
        let metadata = fs::metadata(program).ok()?;
        let identity = Self {
            pid,
            role,
            executable: (metadata.dev(), metadata.ino()),
        };
        identity.state(fd)?;
        Some(identity)
    }

    /// The process must still be the same executable in the same role.
    /// The signal never uses the number read from procfs.
    fn state(&self, fd: &OwnedFd) -> Option<char> {
        let dir = self.directory();
        let executable = fs::metadata(dir.join("exe")).ok()?;
        let command = fs::read(dir.join("cmdline")).ok()?;
        let role = command.strip_suffix(&[0])?.rsplit(|b| *b == 0).next()?;
        if (executable.dev(), executable.ino()) != self.executable
            || role != self.role.argument().as_bytes()
            || getsid(Some(self.pid)).ok()? != self.pid
            || target(fd)? != self.pid
            || ready(fd)
        {
            return None;
        }
        let status = fs::read_to_string(dir.join("status")).ok()?;
        status
            .lines()
            .find_map(|line| line.strip_prefix("State:"))?
            .trim()
            .chars()
            .next()
    }

    fn directory(&self) -> PathBuf {
        format!("/proc/{}", self.pid.as_raw_nonzero()).into()
    }
}

/// Both ends of a pipe share its device and inode. Only its writer
/// belongs to the cleanup helper. Read metadata without opening the pipe.
fn holds_writer(process: &Path, barrier: &OwnedFd) -> bool {
    let Ok(reader) = fs::metadata(format!("/proc/self/fd/{}", barrier.as_raw_fd())) else {
        return false;
    };
    let Ok(files) = fs::read_dir(process.join("fd")) else {
        return false;
    };
    let pipe = PathBuf::from(format!("pipe:[{}]", reader.ino()));
    reader.file_type().is_fifo()
        && files.flatten().any(|entry| {
            // Do not stat the helper's other files, including its device.
            if fs::read_link(entry.path()).as_ref().ok() != Some(&pipe) {
                return false;
            }
            let Ok(file) = fs::metadata(entry.path()) else {
                return false;
            };
            if (file.dev(), file.ino()) != (reader.dev(), reader.ino()) {
                return false;
            }
            let Ok(info) = fs::read_to_string(process.join("fdinfo").join(entry.file_name()))
            else {
                return false;
            };
            info.lines()
                .find_map(|line| line.strip_prefix("flags:"))
                .and_then(|flags| i32::from_str_radix(flags.trim(), 8).ok())
                .is_some_and(|flags| flags & libc::O_ACCMODE == libc::O_WRONLY)
        })
}

fn target(fd: &OwnedFd) -> Option<Pid> {
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd())).ok()?;
    number(&info, "Pid:")
}

fn number(text: &str, name: &str) -> Option<Pid> {
    let id = text.lines().find_map(|line| line.strip_prefix(name))?;
    let value = id.trim().parse::<i32>().ok()?;
    if value > 0 {
        Pid::from_raw(value)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::process::{PidfdFlags, getpid, pidfd_open};

    #[test]
    fn only_a_writer_on_the_exact_barrier_identifies_a_cleanup() {
        let (reader, writer) = std::io::pipe().unwrap();
        let barrier = OwnedFd::from(reader);
        let here = Path::new("/proc/self");
        assert!(holds_writer(here, &barrier));
        let (_other_reader, _other_writer) = std::io::pipe().unwrap();
        drop(writer);
        assert!(!holds_writer(here, &barrier));
    }

    #[test]
    fn a_pidfd_for_an_unrelated_process_does_not_authorize_signalling() {
        let fd = pidfd_open(getpid(), PidfdFlags::empty()).unwrap();
        for role in [Role::Serve, Role::CleanUp] {
            assert!(Identity::verify(&fd, Path::new("/proc/self/exe"), role).is_none());
        }
    }
}
