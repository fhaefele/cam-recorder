//! Asking programs for their version before they are used.

use std::{path::Path, time::Duration};

use crate::{
    Error,
    manifest::{CAMERA_PROGRAM, CameraProgram, Manifest},
    process::{self, Failure},
    version::Printed,
};

/// Enough for a cold disk. No program does anything but print its version.
const LONGEST_START: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 30 });

/// Runs a program and checks that it calls itself `name` and was built with this
/// version from this commit.
pub(crate) fn check_command(
    path: &Path,
    name: &str,
    version: &str,
    commit: &str,
) -> Result<(), Error> {
    let output = version_output(path)?;
    let printed = Printed::read(&output, name);
    if printed.is_some_and(|own| own.version == version && own.commit == Some(commit)) {
        return Ok(());
    }
    Err(Error::Program {
        path: path.to_owned(),
        problem: match printed {
            Some(Printed {
                version: own,
                commit: from,
                ..
            }) if own == version => other_commit(from, commit),
            _ => format!(
                "it says {:?} instead of {:?}",
                output.lines().next().unwrap_or_default(),
                format!("{name} {version}")
            ),
        },
    })
}

fn other_commit(found: Option<&str>, wanted: &str) -> String {
    format!(
        "it was built from commit {}, but this version from {wanted}",
        found.unwrap_or("unknown")
    )
}

/// The same for the camera program, which must also be built with the SDK.
pub(crate) fn check_camera_program(
    path: &Path,
    version: &str,
    commit: &str,
) -> Result<CameraProgram, Error> {
    let output = version_output(path)?;
    let problem = match Printed::read(&output, CAMERA_PROGRAM) {
        None => format!("it is not {CAMERA_PROGRAM}"),
        Some(own) if own.version != version => {
            format!("it has version {}, but the recorder {version}", own.version)
        }
        Some(own) if own.commit != Some(commit) => other_commit(own.commit, commit),
        Some(own) => match own.sdk {
            Some(sdk) => {
                return Ok(CameraProgram {
                    sdk: sdk.to_owned(),
                });
            }
            None => "it was built without the Framegrabber SDK".to_owned(),
        },
    };
    Err(Error::OtherCameraProgram {
        path: path.to_owned(),
        problem,
    })
}

/// Asks all programs of a version whether they belong together.
pub(crate) fn check_programs(directory: &Path, manifest: &Manifest) -> Result<(), Error> {
    for name in manifest.commands() {
        let path = directory.join(name);
        check_command(&path, name, &manifest.version, &manifest.commit)?;
    }
    let Some(expected) = &manifest.camera_program else {
        return Ok(());
    };
    let path = directory.join(CAMERA_PROGRAM);
    let found = check_camera_program(&path, &manifest.version, &manifest.commit)?;
    if found == *expected {
        Ok(())
    } else {
        Err(Error::OtherCameraProgram {
            path,
            problem: format!("it says SDK {} instead of {}", found.sdk, expected.sdk),
        })
    }
}

fn version_output(path: &Path) -> Result<String, Error> {
    run(path).map_err(|problem| Error::Program {
        path: path.to_owned(),
        problem,
    })
}

fn run(path: &Path) -> Result<String, String> {
    match process::run_for_version(path, LONGEST_START) {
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
