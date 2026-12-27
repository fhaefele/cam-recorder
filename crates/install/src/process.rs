//! Running other programs with a time limit.

use std::{
    ffi::CString,
    io::{self, ErrorKind, Read},
    os::unix::{ffi::OsStrExt, process::CommandExt},
    path::Path,
    process::{Child, Command, ExitStatus, Output, Stdio},
    ptr,
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

use rustix::{
    io::Errno,
    process::{Pid, Signal, getpid, getppid, kill_process_group, set_parent_process_death_signal},
};

const PAUSE: Duration = Duration::from_millis(10);
const LONGEST_OUTPUT: u64 = 16 << 20;

pub(crate) struct Finished {
    pub status: ExitStatus,
    pub output: String,
    pub errors: String,
}

#[derive(Debug)]
pub(crate) enum Failure {
    Start(io::Error),
    /// It was ended, because it took too long.
    Late,
}

/// Runs a program that gets no input, in a process group of its own. On the time
/// limit, everything that it started ends with it. If this process ends, the
/// program ends too.
pub(crate) fn run(command: &mut Command, limit: Duration) -> Result<Finished, Failure> {
    run_into(command, Stdio::piped(), limit)
}

/// Like [`run`], but what the program prints goes to `output`.
pub(crate) fn run_into(
    command: &mut Command,
    output: Stdio,
    limit: Duration,
) -> Result<Finished, Failure> {
    prepare(command, output);
    wait_for(command, limit)
}

/// Runs a program that the operator watches, without a time limit. Ctrl+C reaches it
/// as well. If this process ends in another way, the program ends too.
pub(crate) fn run_visibly(command: &mut Command) -> io::Result<Output> {
    end_with_this_thread(command);
    command.spawn()?.wait_with_output()
}

/// Asks a program for its version, like [`run`].
pub(crate) fn run_for_version(path: &Path, limit: Duration) -> Result<Finished, Failure> {
    let mut command = Command::new(path);
    prepare(&mut command, Stdio::piped());
    start_exactly(&mut command, path).map_err(Failure::Start)?;
    wait_for(&mut command, limit)
}

fn prepare(command: &mut Command, output: Stdio) {
    command
        .stdin(Stdio::null())
        .stdout(output)
        .stderr(Stdio::piped())
        .process_group(0);
    end_with_this_thread(command);
}

fn wait_for(command: &mut Command, limit: Duration) -> Result<Finished, Failure> {
    let deadline = Instant::now() + limit;
    let mut child = start(command, deadline).map_err(Failure::Start)?;
    let output = child.stdout.take().map(collect);
    let errors = child.stderr.take().map(collect);
    let mut read = |text: Option<Receiver<String>>| {
        let left = deadline.saturating_duration_since(Instant::now());
        match text.map(|text| text.recv_timeout(left)) {
            None => Ok(String::new()),
            Some(Ok(text)) => Ok(text),
            Some(Err(_)) => {
                end(&mut child);
                Err(Failure::Late)
            }
        }
    };
    let (output, errors) = (read(output)?, read(errors)?);
    loop {
        match child.try_wait().map_err(Failure::Start)? {
            Some(status) => {
                return Ok(Finished {
                    status,
                    output,
                    errors,
                });
            }
            None if Instant::now() > deadline => {
                end(&mut child);
                return Err(Failure::Late);
            }
            None => thread::sleep(PAUSE),
        }
    }
}

/// Reads what a program prints until nobody can write there any more.
fn collect(source: impl Read + Send + 'static) -> Receiver<String> {
    let (sender, text) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = source.take(LONGEST_OUTPUT).read_to_end(&mut bytes);
        let _ = sender.send(String::from_utf8_lossy(&bytes).into_owned());
    });
    text
}

/// Ends a program that nobody has waited for yet, and all that it started.
fn end(child: &mut Child) {
    if let Some(group) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) {
        let _ = kill_process_group(group, Signal::KILL);
    }
    let _ = child.wait();
}

fn start(command: &mut Command, deadline: Instant) -> io::Result<Child> {
    loop {
        match command.spawn() {
            // A process that another thread is starting right now still has the
            // new file open for writing.
            Err(error)
                if error.kind() == ErrorKind::ExecutableFileBusy && Instant::now() < deadline =>
            {
                thread::sleep(PAUSE);
            }
            result => return result,
        }
    }
}

/// Lets the system end the program when the thread ends that starts it, also if this
/// process is killed. The thread has to wait for the program.
fn end_with_this_thread(command: &mut Command) {
    let parent = getpid();
    let prepare = move || {
        set_parent_process_death_signal(Some(Signal::KILL))?;
        // It may have ended before that.
        if getppid() == Some(parent) {
            Ok(())
        } else {
            Err(Errno::SRCH.into())
        }
    };
    // SAFETY: Between fork and exec, this makes only two system calls and
    // allocates nothing.
    unsafe { command.pre_exec(prepare) };
}

/// Starts the program here and not with the standard library, which after other
/// preparations gives a program for another kind of computer to the shell.
fn start_exactly(command: &mut Command, path: &Path) -> io::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let execute = move || {
        let arguments = [path.as_ptr(), c"--version".as_ptr(), ptr::null()];
        // SAFETY: The texts and the list of them end with a zero and live until
        // this returns, which it only does after an error.
        unsafe { libc::execv(path.as_ptr(), arguments.as_ptr()) };
        Err(io::Error::last_os_error())
    };
    // SAFETY: Between fork and exec, this makes only one system call and allocates
    // nothing.
    unsafe { command.pre_exec(execute) };
    Ok(())
}
