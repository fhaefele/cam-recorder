//! Asking programs for their version before they are used.

use std::{
    io::{ErrorKind, Read, pipe},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use crate::{
    Error,
    manifest::{CAMERA_PROGRAM, CameraProgram},
};

/// Enough for a cold disk. No program does anything but print its version.
const LONGEST_START: Duration = Duration::from_secs(30);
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
        (_, _, None | Some("")) => {
            refuse("it was built without the Framegrabber SDK".to_owned())
        }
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
    let (mut reader, writer) = pipe().map_err(|error| error.to_string())?;
    let mut child = start(path, &writer, deadline)?;
    drop(writer);
    let (sender, output) = mpsc::channel();
    thread::spawn(move || {
        let mut text = Vec::new();
        let _ = reader.by_ref().take(1 << 16).read_to_end(&mut text);
        let _ = sender.send(text);
    });
    let text = output.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    let status = loop {
        match child.try_wait().map_err(|error| error.to_string())? {
            Some(status) => break status,
            None if text.is_err() || Instant::now() > deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "it did not print its version within {} s",
                    LONGEST_START.as_secs()
                ));
            }
            None => thread::sleep(PAUSE),
        }
    };
    let text = String::from_utf8_lossy(&text.unwrap_or_default()).into_owned();
    if status.success() {
        Ok(text)
    } else {
        Err(format!(
            "it ended with {status} and printed {:?}",
            text.trim()
        ))
    }
}

fn start(path: &Path, output: &std::io::PipeWriter, deadline: Instant) -> Result<Child, String> {
    loop {
        let copy = |output: &std::io::PipeWriter| {
            output
                .try_clone()
                .map(Stdio::from)
                .map_err(|error| error.to_string())
        };
        let started = Command::new(path)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(copy(output)?)
            .stderr(copy(output)?)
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
