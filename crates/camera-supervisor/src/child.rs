use std::{
    ffi::{OsString, c_int},
    fmt,
    io::{self, ErrorKind, Read, pipe},
    os::{
        fd::OwnedFd,
        unix::{
            net::UnixStream,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::PathBuf,
    process::{Command, ExitStatus},
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{
    ExitReason, FromCameras, Hello, MessageReader, Role, WrongHello, send_all,
};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
    process::{Pid, PidfdFlags, Signal, kill_process_group, pidfd_open, setsid},
};

use crate::output::{Output, OutputReader};

/// How long somebody waits once more for a process that was killed before.
pub const LAST_ATTEMPT: Duration = Duration::from_secs(1);

/// The program that calls the library of the camera vendor.
#[derive(Clone, Debug, Default)]
pub struct CameraProgram {
    pub path: PathBuf,
    /// The [`Role`] follows as the last one.
    pub arguments: Vec<OsString>,
    /// Variables besides those of the recorder.
    pub environment: Vec<(OsString, OsString)>,
}

/// How a process ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// It ended itself.
    Reason(ExitReason),
    /// It ended itself with a code that this protocol does not have.
    Code(i32),
    /// The supervisor or somebody else killed it, or it crashed.
    Signal(i32),
    /// Even killing did not end it, which happens when the driver hangs. It can
    /// still write to its image slots.
    StillRunning,
}

impl fmt::Display for Exit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reason(reason) => write!(f, "the camera process ended because {reason}"),
            Self::Code(code) => write!(f, "the camera process ended with code {code}"),
            Self::Signal(signal) => write!(f, "the camera process ended by signal {signal}"),
            Self::StillRunning => f.write_str(
                "the camera process cannot be ended, the computer probably needs a restart",
            ),
        }
    }
}

impl From<ExitStatus> for Exit {
    fn from(status: ExitStatus) -> Self {
        match (status.code(), status.signal()) {
            (Some(code), _) => ExitReason::from_code(code).map_or(Self::Code(code), Self::Reason),
            (None, Some(signal)) => Self::Signal(signal),
            // Not possible for a process that has ended.
            (None, None) => Self::Code(status.into_raw()),
        }
    }
}

/// A running program with its own session and process group.
///
/// Nobody else waits for it, so its process id stays its own until this does.
#[derive(Debug)]
pub struct Child {
    process: std::process::Child,
    id: Pid,
    /// Becomes readable when the process ends.
    end: OwnedFd,
    output: OutputReader,
    exit: Option<Exit>,
}

impl Child {
    /// Returns the recorder's end of the socket as well.
    pub fn start(program: &CameraProgram, role: Role) -> io::Result<(Self, UnixStream)> {
        let (socket, theirs) = UnixStream::pair()?;
        let (reader, writer) = pipe()?;
        let output = OutputReader::start(reader)?;
        let mut command = Command::new(&program.path);
        command
            .args(&program.arguments)
            .arg(role.argument())
            .envs(program.environment.iter().cloned())
            .stdin(OwnedFd::from(theirs))
            .stdout(writer.try_clone()?)
            .stderr(writer);
        // SAFETY: The closure only makes system calls, which are allowed between
        // fork and exec.
        unsafe { command.pre_exec(separate) };
        let mut process = command.spawn()?;
        // It has no copy of the pipe or the socket after this.
        drop(command);
        let opened = i32::try_from(process.id())
            .ok()
            .and_then(Pid::from_raw)
            .ok_or(Errno::SRCH)
            .and_then(|id| Ok((id, pidfd_open(id, PidfdFlags::empty())?)));
        let (id, end) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                // It has done nothing yet, so this does not take long.
                let _ = process.kill();
                let _ = process.wait();
                return Err(error.into());
            }
        };
        let child = Self {
            process,
            id,
            end,
            output,
            exit: None,
        };
        Ok((child, socket))
    }

    pub fn id(&self) -> u32 {
        self.process.id()
    }

    pub fn output(&self) -> Output {
        self.output.output()
    }

    /// Waits for the end, and then ends what the process has started and left.
    pub fn wait(&mut self, limit: Duration) -> Exit {
        if let Some(exit) = self.exit {
            return exit;
        }
        let deadline = Instant::now() + limit;
        loop {
            let rest = deadline.saturating_duration_since(Instant::now());
            // The conversion fails only for a time that nobody waits for.
            let rest = Timespec::try_from(rest).ok();
            let mut sources = [PollFd::new(&self.end, PollFlags::IN)];
            match poll(&mut sources, rest.as_ref()) {
                Ok(0) => return Exit::StillRunning,
                Err(Errno::INTR) => {}
                // Not known is treated like not ended, because nobody may take the
                // slots back too early or wait here without a limit.
                Err(_) => return Exit::StillRunning,
                Ok(_) => break,
            }
        }
        // The group still exists, because the process is not reaped.
        let _ = kill_process_group(self.id, Signal::KILL);
        let exit = match self.process.wait() {
            Ok(status) => Exit::from(status),
            // Somebody else has reaped it, so nothing is known but its end.
            Err(error) => Exit::Code(error.raw_os_error().unwrap_or(-1)),
        };
        self.output.finish();
        self.exit = Some(exit);
        exit
    }

    pub fn kill(&mut self, limit: Duration) -> Exit {
        if self.exit.is_none() {
            let _ = kill_process_group(self.id, Signal::KILL);
        }
        self.wait(limit)
    }

    /// Exchanges the versions.
    pub fn greet(&self, socket: &UnixStream, deadline: Instant) -> Result<(), GreetError> {
        let mut bytes = [0; Hello::BYTES];
        // A program that ended already may still have left its version, which says
        // more than this error.
        let _ = send_all(socket, &Hello::of_this_process().into_bytes());
        ReadUntil { socket, deadline }.read_exact(&mut bytes)?;
        Hello::from_bytes(&bytes).map_err(GreetError::Wrong)?;
        Ok(())
    }

    /// The only message of a process that does one thing and ends. A process that
    /// has not ended at the deadline is killed.
    pub fn report(&mut self, socket: &UnixStream, deadline: Instant, kill: Duration) -> Report {
        let message = MessageReader::new().read(ReadUntil { socket, deadline });
        let rest = deadline.saturating_duration_since(Instant::now());
        let mut exit = self.wait(rest);
        let timed_out = exit == Exit::StillRunning;
        if timed_out {
            exit = self.kill(kill);
        }
        Report {
            message: message.ok().flatten(),
            timed_out,
            exit,
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        // Does nothing after an end that was noticed.
        self.kill(LAST_ATTEMPT);
    }
}

/// Runs in the new process before the program.
fn separate() -> io::Result<()> {
    // Without the terminal of the recorder, a Ctrl-C there does not end the
    // cameras in the middle of a recording.
    setsid()?;
    // Whatever the recorder has open, and did not mark itself, ends here.
    const ALL: libc::c_uint = libc::c_uint::MAX;
    // SAFETY: The call takes no pointer. It only marks descriptors to be closed
    // by exec, so those that the standard library still needs stay open.
    let result = unsafe { libc::close_range(3, ALL, libc::CLOSE_RANGE_CLOEXEC as c_int) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// See [`Child::report`].
#[derive(Debug)]
pub struct Report {
    pub message: Option<FromCameras>,
    pub timed_out: bool,
    pub exit: Exit,
}

impl Report {
    /// Why there is no message, for the operator.
    pub fn failure(&self, work: &str) -> String {
        if self.timed_out {
            format!("{work} did not end in time")
        } else {
            format!("{work} failed: {}", self.exit)
        }
    }
}

#[derive(Debug)]
pub enum GreetError {
    Wrong(WrongHello),
    /// Its end or the time limit came first.
    NoAnswer,
}

impl From<io::Error> for GreetError {
    fn from(_: io::Error) -> Self {
        Self::NoAnswer
    }
}

/// Reads from a socket with one limit for everything.
#[derive(Debug)]
pub struct ReadUntil<'a> {
    pub socket: &'a UnixStream,
    pub deadline: Instant,
}

impl Read for ReadUntil<'_> {
    fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
        let rest = self.deadline.saturating_duration_since(Instant::now());
        if rest.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        self.socket.set_read_timeout(Some(rest))?;
        self.socket.read(target)
    }
}
