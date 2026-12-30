use std::{
    io::{self, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    sync::{OnceLock, mpsc::Sender},
    thread,
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::ExitReason;
use rustix::{
    event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll},
    io::retry_on_intr,
};

use crate::{outbox::Outbox, outputs::Outputs, session::Work};

/// How long the process may take to stop the hardware and end once it has to.
///
/// The outputs are made safe within the first milliseconds. The rest is for
/// giving the board back, which prevents the driver from freeing memory that the
/// board still writes to.
pub const ENDING_LIMIT: Duration = Duration::from_secs(2);

/// How often the watch looks whether the recorder reads.
const CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// Makes the process end for a reason other than a request to close.
///
/// Any thread can raise it. The first reason counts.
#[derive(Debug)]
pub struct Alarm {
    reason: OnceLock<ExitReason>,
    /// Readable from the alarm on. Nobody reads it, so it wakes every thread.
    wake: OwnedFd,
}

impl Alarm {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            reason: OnceLock::new(),
            wake: eventfd(0, EventfdFlags::CLOEXEC)?,
        })
    }

    pub fn raise(&self, reason: ExitReason) {
        if self.reason.set(reason).is_ok() {
            // Cannot fail, because the counter has room for one more.
            let _ = rustix::io::write(&self.wake, &1_u64.to_ne_bytes());
        }
    }

    /// Raises the alarm and tells the operator why.
    pub fn raise_with(&self, reason: ExitReason, text: impl std::fmt::Display) {
        self.raise(reason);
        // Afterwards, because writing can block.
        let _ = writeln!(io::stderr(), "camera process: {text}");
    }

    pub fn raised(&self) -> Option<ExitReason> {
        self.reason.get().copied()
    }

    pub fn wait(&self) {
        while self.raised().is_none() {
            let mut wake = [PollFd::new(&self.wake, PollFlags::IN)];
            if poll(&mut wake, None).is_err() {
                thread::sleep(CHECK_INTERVAL);
            }
        }
    }
}

/// Everything outside of this process that can make it end.
#[derive(Debug)]
pub struct Sources {
    pub socket: UnixStream,
    /// The process of the recorder.
    pub recorder: OwnedFd,
    /// Requests of the system or the operator to end.
    pub signals: OwnedFd,
}

/// Raises the alarm if the recorder is gone or frozen, if a signal arrives, or if switching
/// an output hangs.
/// After any alarm it sees to it that the process ends.
///
/// The end of the socket is the first sign of a dead recorder: the kernel closes
/// it before it reports the end of the process. A copy of the recorder's end in
/// another process would hide that, so the recorder is watched itself too. A
/// signal at the death of the parent, `PR_SET_PDEATHSIG`, is not used. It is sent
/// when the thread ends that started this process, which need not be its end.
///
/// While the board is being opened the process may live for `longest_opening` more. That
/// cannot be interrupted, and it stops the pulses that an earlier process may have left,
/// so it is worth waiting for.
///
/// This thread calls nothing that can block, so that the limit always holds.
pub fn watch(
    sources: &Sources,
    alarm: &Alarm,
    out: &Outbox,
    outputs: &Outputs,
    work: &Sender<Work>,
    longest_opening: Duration,
) -> ! {
    let interval = Timespec {
        tv_sec: 0,
        tv_nsec: CHECK_INTERVAL.subsec_nanos().into(),
    };
    while alarm.raised().is_none() {
        let mut polled = [
            PollFd::new(&sources.socket, PollFlags::RDHUP),
            PollFd::new(&sources.recorder, PollFlags::IN),
            PollFd::new(&sources.signals, PollFlags::IN),
            PollFd::new(&alarm.wake, PollFlags::IN),
        ];
        let result = retry_on_intr(|| poll(&mut polled, Some(&interval)));
        let [socket, recorder, signal, _] = polled.map(|source| !source.revents().is_empty());
        if result.is_err() || socket || recorder {
            alarm.raise(ExitReason::RecorderGone);
        } else if signal {
            alarm.raise(ExitReason::Terminated);
        } else if out.has_stopped() {
            alarm.raise(ExitReason::RecorderNotReading);
        } else if outputs.is_overdue() {
            // The guards try it themselves now.
            alarm.raise(ExitReason::Hung);
        }
    }
    let _ = work.send(Work::End);
    let raised = Instant::now();
    let mut opened = raised;
    while opened.elapsed() < ENDING_LIMIT {
        thread::sleep(CHECK_INTERVAL);
        if outputs.is_opening() && raised.elapsed() < longest_opening {
            opened = Instant::now();
        }
    }
    outputs.exit(match alarm.raised() {
        // The main thread may be the one that panicked.
        Some(ExitReason::Panicked) => ExitReason::Panicked,
        _ => ExitReason::Hung,
    })
}

/// Ends all threads at once. No exit handler runs, because the library of the
/// vendor has crashed in its own.
pub fn exit(reason: ExitReason) -> ! {
    exit_with(reason.code())
}

fn exit_with(code: i32) -> ! {
    // SAFETY: This takes no pointer and does not return.
    unsafe { libc::_exit(code) }
}

/// Prints the answer to a question that needs no cameras, and ends the program like
/// everything here, without the exit handlers of the vendor's library.
pub fn answer(text: &str) -> ! {
    let mut output = io::stdout().lock();
    let printed = output
        .write_all(text.as_bytes())
        .and_then(|()| output.flush());
    exit_with(printed.is_err().into())
}

/// Lets no program that this process starts have its files. One of them is the locked device
/// file of the board, which shall be free as soon as this process has ended.
pub fn keep_files() -> io::Result<()> {
    const ALL: libc::c_uint = libc::c_uint::MAX;
    // musl has no close_range wrapper. Use the same syscall as the supervisor.
    let mark = libc::CLOSE_RANGE_CLOEXEC as libc::c_int;
    // SAFETY: The call takes no pointer and only marks descriptors for close on exec.
    let result = unsafe { libc::syscall(libc::SYS_close_range, 3 as libc::c_uint, ALL, mark) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Duplicates the standard input, which is the socket, and puts nothing in its
/// place, so that no library and no child can read from the recorder.
pub fn take_socket() -> io::Result<UnixStream> {
    let socket = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    // Fails for everything else, such as a terminal.
    socket.peer_addr()?;
    rustix::stdio::dup2_stdin(std::fs::File::open("/dev/null")?)?;
    Ok(socket)
}
