//! Running other programs with a time limit.

use std::{
    io::{self, ErrorKind, Read},
    os::unix::process::CommandExt,
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

use rustix::process::{Pid, Signal, kill_process_group};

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
/// limit, everything that it started ends with it.
pub(crate) fn run(command: &mut Command, limit: Duration) -> Result<Finished, Failure> {
    run_into(command, Stdio::piped(), limit)
}

/// Like [`run`], but what the program prints goes to `output`.
pub(crate) fn run_into(
    command: &mut Command,
    output: Stdio,
    limit: Duration,
) -> Result<Finished, Failure> {
    let deadline = Instant::now() + limit;
    command
        .stdin(Stdio::null())
        .stdout(output)
        .stderr(Stdio::piped())
        .process_group(0);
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
