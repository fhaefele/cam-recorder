//! Asking programs for their version before they are used.

use std::{
    io::{ErrorKind, Read},
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

use rustix::process::{Pid, Signal, kill_process_group};

use crate::{
    Error,
    manifest::{CAMERA_PROGRAM, CameraProgram},
};

/// Enough for a cold disk. No program does anything but print its version.
const LONGEST_START: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 30 });
const PAUSE: Duration = Duration::from_millis(10);

/// Runs a program and checks that it calls itself `name` in this version.
pub(crate) fn check_command(path: &Path, name: &str, version: &str) -> Result<(), Error> {
    let output = version_output(path)?;
    let expected = format!("{name} {version}");
    if output.lines().next() == Some(&expected) {
        return Ok(());
    }
    Err(Error::Program {
        path: path.to_owned(),
        problem: format!(
            "it says {:?} instead of {expected:?}",
            output.lines().next().unwrap_or_default()
        ),
    })
}

/// Checks that a camera program was built with the SDK from the same commit as
/// the recorder.
///
/// It prints its name and version, then a line `commit COMMIT` and, if it was
/// built with the SDK, a line `sdk VERSION`. Other lines come from the library
/// of the vendor and are ignored.
pub(crate) fn check_camera_program(
    path: &Path,
    version: &str,
    commit: &str,
) -> Result<CameraProgram, Error> {
    let output = version_output(path)?;
    let value = |key: &str| {
        output
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(' '))
            .map(str::trim)
    };
    let refuse = |problem: String| {
        Err(Error::OtherCameraProgram {
            path: path.to_owned(),
            problem,
        })
    };
    match (value(CAMERA_PROGRAM), value("commit"), value("sdk")) {
        (None, ..) => refuse(format!("it is not {CAMERA_PROGRAM}")),
        (Some(found), ..) if found != version => refuse(format!(
            "it has version {found}, but the recorder {version}"
        )),
        (_, found, _) if found != Some(commit) => refuse(format!(
            "it was built from commit {}, but the recorder from {commit}",
            found.unwrap_or("unknown")
        )),
        (_, _, None | Some("")) => refuse("it was built without the Framegrabber SDK".to_owned()),
        (_, _, Some(sdk)) => Ok(CameraProgram {
            sdk: sdk.to_owned(),
        }),
    }
}

fn version_output(path: &Path) -> Result<String, Error> {
    run(path).map_err(|problem| Error::Program {
        path: path.to_owned(),
        problem,
    })
}

fn run(path: &Path) -> Result<String, String> {
    let deadline = Instant::now() + LONGEST_START;
    let mut child = start(path, deadline)?;
    let output = child.stdout.take().map(collect);
    let errors = child.stderr.take().map(collect);
    let late = format!(
        "it did not print its version and end within {} s",
        LONGEST_START.as_secs()
    );
    let mut read = |text: Option<Receiver<String>>| {
        let left = deadline.saturating_duration_since(Instant::now());
        text.and_then(|text| text.recv_timeout(left).ok())
            .ok_or_else(|| {
                end(&mut child);
                late.clone()
            })
    };
    let (output, errors) = (read(output)?, read(errors)?);
    let status = loop {
        match child.try_wait().map_err(|error| error.to_string())? {
            Some(status) => break status,
            None if Instant::now() > deadline => {
                end(&mut child);
                return Err(late);
            }
            None => thread::sleep(PAUSE),
        }
    };
    if status.success() {
        Ok(output)
    } else {
        Err(format!(
            "it ended with {status} and printed {:?}",
            format!("{output}{errors}").trim()
        ))
    }
}

/// Reads what a program prints until nobody can write there any more.
fn collect(source: impl Read + Send + 'static) -> Receiver<String> {
    let (sender, text) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = source.take(1 << 16).read_to_end(&mut bytes);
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

fn start(path: &Path, deadline: Instant) -> Result<Child, String> {
    loop {
        let started = Command::new(path)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn();
        match started {
            Ok(child) => return Ok(child),
            // A process that another thread is starting right now still has the
            // new file open for writing.
            Err(error)
                if error.kind() == ErrorKind::ExecutableFileBusy && Instant::now() < deadline =>
            {
                thread::sleep(PAUSE);
            }
            Err(error) => return Err(format!("it does not start: {error}")),
        }
    }
}
