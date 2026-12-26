//! Signals that ask the process to end.

use std::{
    ffi::OsStr,
    io,
    mem::MaybeUninit,
    os::{
        fd::{FromRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    process::Command,
    ptr,
};

use rustix::{
    io::Errno,
    process::{Pid, Signal, getpid, getppid, set_parent_process_death_signal},
};

/// A service that is stopped, a computer that shuts down, a terminal and a user
/// send these. Their default is an end without stopping the hardware.
const ENDING: [libc::c_int; 4] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT];

/// Keeps these signals from ending the process, and returns a descriptor that
/// becomes readable when one arrives.
///
/// Every thread that starts later inherits this, those of the vendor's library
/// too, so it has to happen before the first one. A handler would not need that,
/// but it could interrupt a call of the driver.
pub fn block() -> io::Result<OwnedFd> {
    let mut ending = empty_set();
    for signal in ENDING {
        // SAFETY: The set is initialised, and the signal exists.
        unsafe { libc::sigaddset(&raw mut ending, signal) };
    }
    set_mask(libc::SIG_BLOCK, &ending)?;
    // SAFETY: The set is initialised, and -1 asks for a new descriptor.
    let descriptor = unsafe { libc::signalfd(-1, &raw const ending, libc::SFD_CLOEXEC) };
    if descriptor < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The descriptor was just opened, and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(descriptor) })
}

/// A program that an implementation of the cameras runs for its own purposes, such
/// as a tool of the vendor.
///
/// A child inherits blocked signals, and most programs do not expect that. So it
/// gets none, and a signal for the whole process group ends it as usual. The
/// output that it was switching is then unknown, which leads to another attempt or
/// to a cleanup. It also ends with the thread that started it, so that it cannot
/// switch anything after this process has ended. The thread has to wait for it.
pub fn tool(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    let this_process = getpid();
    let prepare = move || {
        set_mask(libc::SIG_SETMASK, &empty_set())?;
        end_with_parent(this_process)
    };
    // SAFETY: The closure only makes system calls, which are allowed between fork
    // and exec.
    unsafe { command.pre_exec(prepare) };
    command
}

/// Fails if the parent has ended before it could be watched.
fn end_with_parent(parent: Pid) -> io::Result<()> {
    set_parent_process_death_signal(Some(Signal::KILL))?;
    if getppid() == Some(parent) {
        Ok(())
    } else {
        Err(Errno::SRCH.into())
    }
}

fn empty_set() -> libc::sigset_t {
    let mut set = MaybeUninit::uninit();
    // SAFETY: This initialises the whole set, and it cannot fail.
    unsafe {
        libc::sigemptyset(set.as_mut_ptr());
        set.assume_init()
    }
}

fn set_mask(how: libc::c_int, set: &libc::sigset_t) -> io::Result<()> {
    // SAFETY: The set is initialised, and the previous one is not asked for.
    match unsafe { libc::pthread_sigmask(how, set, ptr::null_mut()) } {
        0 => Ok(()),
        error => Err(io::Error::from_raw_os_error(error)),
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, process::Stdio, thread, time::Duration};

    use super::*;

    /// The signals that a program started by this has blocked.
    fn blocked(mut command: Command) -> u64 {
        let output = command.args(["SigBlk", "/proc/self/status"]).output();
        let output = String::from_utf8(output.unwrap().stdout).unwrap();
        u64::from_str_radix(output.split_whitespace().last().unwrap(), 16).unwrap()
    }

    #[test]
    fn a_tool_gets_no_blocked_signal() {
        // Blocks them only for this thread.
        thread::spawn(|| {
            let _signals = block().unwrap();
            assert_ne!(blocked(Command::new("grep")), 0);
            assert_eq!(blocked(tool("grep")), 0);
        })
        .join()
        .unwrap();
    }

    /// The process that started this one ended in between, so another one is the
    /// parent now.
    #[test]
    fn a_tool_whose_parent_is_gone_already_does_not_start() {
        let mut orphan = Command::new("true");
        // SAFETY: As in `tool`.
        unsafe { orphan.pre_exec(|| end_with_parent(Pid::INIT)) };
        assert!(orphan.status().is_err());
    }

    #[test]
    fn a_tool_ends_with_the_thread_that_started_it() {
        let start = || {
            let mut sleep = tool("sleep");
            sleep.arg("1000").stdout(Stdio::null()).spawn().unwrap()
        };
        let mut tool = thread::spawn(start).join().unwrap();
        let end = (0..3000).find_map(|_| {
            thread::sleep(Duration::from_millis(10));
            tool.try_wait().unwrap()
        });
        let _ = tool.kill();
        assert_eq!(end.map(|status| status.code()), Some(None));
        assert!(!fs::exists(format!("/proc/{}", tool.id())).unwrap());
    }
}
