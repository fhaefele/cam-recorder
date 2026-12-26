use std::{
    io::{self, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    sync::{Arc, OnceLock, Weak, mpsc::Sender},
    thread,
    time::Duration,
};

use cam_recorder_camera_protocol::ExitReason;
use rustix::{
    event::{EventfdFlags, PollFd, PollFlags, eventfd, poll},
    io::retry_on_intr,
};

use crate::{session::Work, spawn};

/// How long the process may take to stop the hardware and end once it has to.
///
/// The outputs are made safe within the first milliseconds. The rest is for
/// giving the board back, which prevents the driver from freeing memory that the
/// board still writes to.
pub const ENDING_LIMIT: Duration = Duration::from_secs(2);

/// Makes the process end for a reason other than a request to close.
///
/// Any thread can raise it. The first reason counts.
#[derive(Debug)]
pub struct Alarm {
    reason: OnceLock<ExitReason>,
    wake: OwnedFd,
    outputs: OnceLock<Weak<dyn SafeOutputs>>,
}

/// Can make the outputs safe while every other thread hangs.
pub trait SafeOutputs: Send + Sync + std::fmt::Debug {
    /// Nothing can switch the outputs on after this call has begun.
    fn forbid(&self);
    fn lower_acknowledgement(&self);
    fn stop_triggers(&self);
}

impl Alarm {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            reason: OnceLock::new(),
            wake: eventfd(0, EventfdFlags::CLOEXEC)?,
            outputs: OnceLock::new(),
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

    pub fn protect(&self, outputs: Weak<dyn SafeOutputs>) {
        // The cameras are opened once.
        let _ = self.outputs.set(outputs);
    }
}

/// Watches the recorder, and ends the process if the alarm is raised.
///
/// The end of the socket is the first sign of a dead recorder: the kernel closes
/// it before it reports the end of the process. A copy of the recorder's end in
/// another process would hide that, so the recorder is watched itself too. A
/// signal at the death of the parent, `PR_SET_PDEATHSIG`, is not used. It is sent
/// when the thread ends that started this process, and it could only end this
/// process without making the outputs safe.
///
/// This thread calls nothing that can block, so that the limit always holds.
pub fn watch(socket: &UnixStream, recorder: &OwnedFd, alarm: &Arc<Alarm>, work: &Sender<Work>) {
    while alarm.raised().is_none() {
        let mut sources = [
            PollFd::new(socket, PollFlags::RDHUP),
            PollFd::new(recorder, PollFlags::IN),
            PollFd::new(&alarm.wake, PollFlags::IN),
        ];
        let result = retry_on_intr(|| poll(&mut sources, None));
        let [socket, recorder, _] = sources.map(|source| !source.revents().is_empty());
        if result.is_err() || socket || recorder {
            alarm.raise(ExitReason::RecorderGone);
        }
    }
    if let Some(outputs) = alarm.outputs.get().and_then(Weak::upgrade) {
        outputs.forbid();
        // One thread each, because one of them may hang. If the system has no
        // thread left, the main thread still does both.
        let lower = Arc::clone(&outputs);
        let _ = spawn("lower output", move || lower.lower_acknowledgement());
        let _ = spawn("stop pulses", move || outputs.stop_triggers());
    }
    let _ = work.send(Work::End);
    thread::sleep(ENDING_LIMIT);
    match alarm.raised() {
        // The main thread may be the one that panicked.
        Some(ExitReason::Panicked) => exit(ExitReason::Panicked),
        _ => exit(ExitReason::Hung),
    }
}

/// Ends all threads at once. No exit handler runs, because the library of the
/// vendor has crashed in its own.
pub fn exit(reason: ExitReason) -> ! {
    // SAFETY: This takes no pointer and does not return.
    unsafe { libc::_exit(reason.code()) }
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
