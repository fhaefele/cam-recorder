use std::{
    ffi::{OsString, c_int},
    fmt,
    fs::File,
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
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{
    ExitReason, FromCameras, Hello, MessageReader, ReadError, ReleaseReport, Role, WrongHello,
    send_all,
};
use rustix::{
    io::{Errno, FdFlags, fcntl_setfd},
    process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, setsid, waitid},
};

use crate::output::{Output, OutputReader};

/// How long somebody waits once more for a process that was killed before.
pub const LAST_ATTEMPT: Duration = Duration::from_secs(1);

/// How often a wait for the end of a process looks at it.
const CHECK_INTERVAL: Duration = Duration::from_millis(1);

/// The program that calls the library of the camera vendor.
#[derive(Clone, Debug, Default)]
pub struct CameraProgram {
    pub path: PathBuf,
    /// The [`Role`] follows as the last one.
    pub arguments: Vec<OsString>,
    /// Variables besides those of the recorder.
    pub environment: Vec<(OsString, OsString)>,
    #[cfg(test)]
    pub before_spawn: Option<Arc<std::sync::Mutex<()>>>,
    /// Hold every launch until its own timeout, then count each late spawn.
    #[cfg(test)]
    pub stalled_spawns: Option<Arc<std::sync::Mutex<usize>>>,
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

/// No other process may start while the system is still starting or ending one.
#[derive(Debug)]
pub enum Stuck {
    Starting(JoinHandle<()>),
    Running(Child),
}

impl Stuck {
    pub fn ended(&mut self) -> bool {
        match self {
            Self::Starting(worker) => worker.is_finished(),
            Self::Running(child) => child.wait(LAST_ATTEMPT) != Exit::StillRunning,
        }
    }

    pub fn error(&self) -> crate::StartError {
        match self {
            Self::Starting(_) => crate::StartError::Program(spawn_timeout()),
            Self::Running(child) => crate::StartError::PreviousStillRuns { id: child.id() },
        }
    }
}

fn spawn_timeout() -> io::Error {
    io::Error::new(
        ErrorKind::TimedOut,
        "the system did not finish starting the camera program in time",
    )
}

/// A running program with its own session and process group.
///
/// Nobody else waits for it, so its process id stays its own until this does.
#[derive(Debug)]
pub struct Child {
    process: std::process::Child,
    id: Pid,
    role: Role,
    output: OutputReader,
    exit: Option<Exit>,
}

impl Child {
    /// The system can hang between fork and exec. Only the caller sends the
    /// greeting that lets a process use the board.
    pub fn start_until(
        program: &CameraProgram,
        role: Role,
        device: &Arc<File>,
        barrier: Option<Arc<io::PipeWriter>>,
        deadline: Instant,
    ) -> Result<(Self, UnixStream), (io::Error, Option<Stuck>)> {
        #[cfg(test)]
        let _hold = program
            .stalled_spawns
            .as_ref()
            .map(|gate| gate.lock().unwrap());
        let (program, device) = (program.clone(), Arc::clone(device));
        // A late child stays with the worker, even if the deadline and the
        // return from spawn coincide.
        let (send, receive) = mpsc::sync_channel(0);
        let worker = thread::Builder::new()
            .name("start cameras".into())
            .spawn(move || {
                let started = Self::start(&program, role, &device, barrier);
                if let Err(mpsc::SendError(Ok((mut child, socket)))) = send.send(started) {
                    drop(socket);
                    child.kill(LAST_ATTEMPT);
                    child.reap();
                }
            })
            .map_err(|error| (error, None))?;
        let left = deadline.saturating_duration_since(Instant::now());
        match receive.recv_timeout(left) {
            Ok(result) => result.map_err(|error| (error, None)),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                Err((spawn_timeout(), Some(Stuck::Starting(worker))))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err((
                io::Error::other("camera launch thread ended unexpectedly"),
                None,
            )),
        }
    }

    /// Returns the recorder's end of the socket as well.
    ///
    /// The process gets the very same open `device`. So the lock on it lasts until the
    /// process has ended, also if the recorder is killed before.
    pub fn start(
        program: &CameraProgram,
        role: Role,
        device: &Arc<File>,
        barrier: Option<Arc<io::PipeWriter>>,
    ) -> io::Result<(Self, UnixStream)> {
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
        let device = Arc::clone(device);
        let prepare = move || {
            separate()?;
            if let Some(writer) = &barrier {
                fcntl_setfd(&**writer, FdFlags::empty())?;
            }
            Ok(fcntl_setfd(&*device, FdFlags::empty())?)
        };
        // SAFETY: The closure only makes system calls, which are allowed between
        // fork and exec.
        unsafe { command.pre_exec(prepare) };
        #[cfg(test)]
        if let Some(gate) = &program.before_spawn {
            drop(gate.lock().unwrap());
        }
        #[cfg(test)]
        if let Some(gate) = &program.stalled_spawns {
            *gate.lock().unwrap() += 1;
        }
        let process = command.spawn()?;
        // It has no copy of the pipe or the socket after this.
        drop(command);
        let child = Self {
            id: Pid::from_child(&process),
            role,
            process,
            output,
            exit: None,
        };
        Ok((child, socket))
    }

    pub fn is_cleanup(&self) -> bool {
        self.role == Role::CleanUp
    }

    pub fn id(&self) -> u32 {
        self.process.id()
    }

    pub fn output(&self) -> Output {
        self.output.output()
    }

    pub fn take_output(&self) -> Output {
        self.output.take_output()
    }

    /// Waits for the end, and then ends what the process has started and left.
    pub fn wait(&mut self, limit: Duration) -> Exit {
        if let Some(exit) = self.exit {
            return exit;
        }
        let deadline = Instant::now() + limit;
        // Asks again and again, because nothing that waits can be had for certain. It leaves
        // the process as it is, so that its id stays its own.
        let ended = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        loop {
            match waitid(WaitId::Pid(self.id), ended) {
                Ok(Some(_)) => break,
                Err(Errno::INTR) => continue,
                Err(Errno::CHILD) => {
                    // Somebody else has reaped it, so nothing is known but its end. Its id
                    // can belong to another process now.
                    let exit = Exit::Code(Errno::CHILD.raw_os_error());
                    self.output.finish();
                    self.exit = Some(exit);
                    return exit;
                }
                // Not known is treated like not ended, because nobody may take the
                // slots back too early.
                Ok(None) | Err(_) => {}
            }
            let rest = deadline.saturating_duration_since(Instant::now());
            if rest.is_zero() {
                return Exit::StillRunning;
            }
            thread::sleep(rest.min(CHECK_INTERVAL));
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

    /// Only a detached worker can wait this long. Leave the id reserved
    /// until wait has ended the rest of the group.
    pub fn reap(mut self) {
        while self.wait(Duration::ZERO) == Exit::StillRunning {
            let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
            if waitid(WaitId::Pid(self.id), options).is_err() {
                thread::sleep(LAST_ATTEMPT);
            }
        }
    }

    pub fn kill(&mut self, limit: Duration) -> Exit {
        if self.exit.is_none() {
            let _ = kill_process_group(self.id, Signal::KILL);
        }
        self.wait(limit)
    }

    /// Only a live, unreaped child is ever reported to the keeper.
    pub fn announce_cleanup(&self, keeper: &crate::Keeper) {
        debug_assert_eq!(self.role, Role::CleanUp);
        keeper.cleaning(self.id);
    }

    /// Exchanges the versions.
    pub fn greet(
        &self,
        socket: &UnixStream,
        deadline: Instant,
        keeper: Option<&crate::Keeper>,
    ) -> Result<(), GreetError> {
        if let Some(keeper) = keeper {
            keeper
                .watch(self.id, self.role, deadline)
                .map_err(GreetError::Keeper)?;
        }
        if Instant::now() >= deadline {
            return Err(GreetError::NoAnswer);
        }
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
    ///
    /// It counts only if no other one follows and if the end of the process does not
    /// contradict what it says about the outputs.
    pub fn report(&mut self, socket: &UnixStream, deadline: Instant, kill: Duration) -> Report {
        let mut reader = MessageReader::new();
        let mut next = |deadline| reader.read(ReadUntil { socket, deadline });
        let message = next(deadline).ok().flatten();
        let rest = deadline.saturating_duration_since(Instant::now());
        let mut exit = self.wait(rest);
        // A final poll after the deadline, or a race with kill, can still
        // observe a normal exit. Neither establishes timely completion.
        let timed_out = exit == Exit::StillRunning || Instant::now() >= deadline;
        if exit == Exit::StillRunning {
            exit = self.kill(kill);
        }
        // The connection has ended with the process.
        let is_last = matches!(
            next(Instant::now() + kill),
            Ok(None) | Err(ReadError::Io(_))
        );
        let is_denied = exit == Exit::Reason(ExitReason::OutputsUnknown)
            && message.as_ref().is_some_and(says_that_outputs_are_safe);
        let is_contradicted = message.is_some() && (!is_last || is_denied);
        Report {
            message: message.filter(|_| !is_contradicted),
            is_contradicted,
            timed_out,
            exit,
        }
    }
}

fn says_that_outputs_are_safe(message: &FromCameras) -> bool {
    match message {
        FromCameras::CleanedUp(report) => report.outputs_are_safe(),
        FromCameras::Found(discovery) => {
            let released = discovery.released.as_ref();
            released.is_none_or(ReleaseReport::outputs_are_safe)
        }
        _ => false,
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        // Does nothing after an end that was noticed.
        self.kill(LAST_ATTEMPT);
    }
}

/// Runs in the new process before the program.
pub(super) fn separate() -> io::Result<()> {
    // Without the terminal of the recorder, a Ctrl-C there does not end the
    // cameras in the middle of a recording.
    setsid()?;
    // Whatever the recorder has open, and did not mark itself, ends here.
    const ALL: libc::c_uint = libc::c_uint::MAX;
    let mark = libc::CLOSE_RANGE_CLOEXEC as c_int;
    // SAFETY: The call takes no pointer. It only marks descriptors to be closed
    // by exec, so those that the standard library still needs stay open. The
    // libc of the portable build has no function for it.
    let result = unsafe { libc::syscall(libc::SYS_close_range, 3 as libc::c_uint, ALL, mark) };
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
    is_contradicted: bool,
    pub timed_out: bool,
    pub exit: Exit,
}

impl Report {
    pub fn finished(&self) -> bool {
        !self.timed_out && self.exit == Exit::Reason(ExitReason::Finished)
    }

    /// Why the operation failed, even if a report arrived.
    pub fn failure(&self, work: &str) -> String {
        if self.is_contradicted {
            format!("{work} contradicts its own report: {}", self.exit)
        } else if self.timed_out {
            format!("{work} did not end in time")
        } else {
            format!("{work} failed: {}", self.exit)
        }
    }
}

#[derive(Debug)]
pub enum GreetError {
    Keeper(io::Error),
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Whatever the system has left for it, no wait is without a limit.
    #[test]
    fn a_process_that_does_not_end_holds_nobody_up() {
        let program = CameraProgram {
            path: "/bin/sh".into(),
            arguments: ["-c", "exec sleep 1000"].map(Into::into).into(),
            ..CameraProgram::default()
        };
        let device = Arc::new(File::open("/dev/null").unwrap());
        let begin = Instant::now();
        let (mut child, _socket) = Child::start(&program, Role::Serve, &device, None).unwrap();
        assert_eq!(child.wait(Duration::ZERO), Exit::StillRunning);
        assert_eq!(child.wait(Duration::from_millis(100)), Exit::StillRunning);
        assert!(begin.elapsed() < Duration::from_secs(10));
        let killed = child.kill(Duration::from_secs(10));
        assert_eq!(killed, Exit::Signal(Signal::KILL.as_raw()));
        assert_eq!(child.wait(Duration::ZERO), killed);
    }
}
