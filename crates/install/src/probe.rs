//! Asking programs for their version before they are used.

use std::{path::Path, process::Command, time::Duration};

use crate::{
    Error,
    manifest::{CAMERA_PROGRAM, CameraProgram},
    process::{self, Failure},
};

/// Enough for a cold disk. No program does anything but print its version.
const LONGEST_START: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 30 });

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
    match process::run(Command::new(path).arg("--version"), LONGEST_START) {
        Ok(ended) if ended.status.success() => Ok(ended.output),
        Ok(ended) => Err(format!(
            "it ended with {} and printed {:?}",
            ended.status,
            format!("{}{}", ended.output, ended.errors).trim()
        )),
        Err(Failure::Start(error)) => Err(format!("it does not start: {error}")),
        Err(Failure::Late) => Err(format!(
            "it did not print its version and end within {} s",
            LONGEST_START.as_secs()
        )),
    }
}
