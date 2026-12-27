//! `check`: whether a session could be recorded now.

mod report;
mod required;

pub use required::required_comparisons;

use crate::{
    Cameras,
    session::{broken_timing, load_session},
};
use cam_recorder_budget::{MeasureError, ThisMachine, file_size_limit};
use cam_recorder_cli::{ColorArgument, console, path};
use cam_recorder_config::LoadedSession;
use cam_recorder_events::{Failure, Outcome, error_text};
use cam_recorder_output::{OutputError, Retained, check_output};
use clap::Args;
use report::{Report, Resources};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    process::ExitCode,
};

/// Check whether a session could be recorded now, without changing anything
///
/// Compares the session TOML with the connected hardware, memory, disk space
/// and access to the recording directory. No camera is started and no setting
/// is written.
///
/// Not checked are the front inputs, the acknowledgement output and the
/// terminal. Only `record` can do that.
#[derive(Args)]
pub(crate) struct Arguments {
    /// The session TOML with all camera and recording settings
    #[arg(long, value_name = "PATH", value_parser = path())]
    config: PathBuf,
    /// Print one JSON document with every check
    #[arg(long, conflicts_with = "verbose")]
    json: bool,
    /// Show every check, the exact estimates and all settings
    #[arg(short, long)]
    verbose: bool,
    #[command(flatten)]
    color: ColorArgument,
}

/// How the connected hardware compares with a session.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HardwareFindings {
    /// Everything that was compared, whether it fits or not. A session is ready
    /// only if all of [`required_comparisons`] are here, because what nobody has
    /// compared is unknown. Without a camera, its other comparisons can be left
    /// out, and the same goes for the board and for unknown capabilities.
    pub comparisons: Vec<Comparison>,
    /// The image buffers of each camera by hardware ID, as far as known.
    pub buffer_counts: BTreeMap<String, u64>,
}

/// One value of the session and what the hardware has or can do.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Comparison {
    /// Such as `hardware.applet` or `camera2.exposure_us`.
    pub name: String,
    pub expected: Value,
    /// An object with `minimum` and `maximum` is a range.
    pub actual: Value,
    pub passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclusive_minimum: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<&'static str>,
}

/// The recording directory after trying to use it.
struct Output {
    will_create: bool,
    problem: Option<String>,
    retained: Option<String>,
}

pub(crate) fn run(arguments: &Arguments, cameras: &mut impl Cameras) -> ExitCode {
    let ColorArgument { color } = arguments.color;
    let mut camera_output = String::new();
    let checked = load_session(&arguments.config).and_then(|session| {
        let report = check(&session, cameras, &mut camera_output)?;
        let text = if arguments.json {
            report.json()
        } else {
            report.text(arguments.verbose, console::style(color))
        };
        Ok((report.outcome(), text, report.failure().cloned()))
    });
    if arguments.verbose || !matches!(checked, Ok((Outcome::Ok, ..))) {
        console::show_camera_output(&camera_output);
    }
    match checked {
        Ok((outcome, text, None)) => console::report(outcome, &text),
        Ok((_, text, Some(failure))) => {
            console::fail_with_report(&failure, &text, arguments.json, color)
        }
        Err(failure) => console::fail(&failure, arguments.json, color),
    }
}

fn check<'a>(
    session: &'a LoadedSession,
    cameras: &mut impl Cameras,
    camera_output: &mut String,
) -> Result<Report<'a>, Failure> {
    const INTERRUPTED: &str = "Configuration check interrupted before startup";
    let compared = cameras.compare(session, camera_output);
    let (hardware, not_found) = match compared.map_err(|error| error.into_failure(INTERRUPTED)) {
        Ok(hardware) => (hardware, None),
        Err(failure) if failure.outcome == Outcome::Interrupted => return Err(failure),
        // Everything else can still be checked.
        Err(failure) => (HardwareFindings::default(), Some(failure)),
    };
    let directory = session.session.directory();
    let (output, disk) = try_output(directory);
    let settings = session.session.settings();
    Ok(Report {
        session,
        resources: Resources::new(
            settings,
            &hardware.buffer_counts,
            &ThisMachine,
            disk,
            file_size_limit(),
        ),
        broken_timing: broken_timing(session),
        comparisons: hardware.comparisons,
        not_found,
        output,
    })
}

/// Tries to store a file and also returns the closest directory that exists.
fn try_output(directory: &Path) -> (Output, Result<PathBuf, MeasureError>) {
    let error = match check_output(directory) {
        Ok(access) => {
            let output = Output {
                will_create: access.will_create,
                problem: None,
                retained: None,
            };
            return (output, Ok(access.probed));
        }
        Err(error) => error,
    };
    let cause = error_text(&error);
    let (problem, retained) = match error {
        OutputError::Probe(error) => {
            let retained = error.retained().find_map(|retained| match retained {
                Retained::At(path) => Some(path.display().to_string()),
                Retained::Unknown => None,
            });
            let problem = format!("Cannot prepare {}: {cause}", directory.display());
            (problem, retained)
        }
        OutputError::Access { .. } | OutputError::Run { .. } => (cause, None),
    };
    let output = Output {
        will_create: false,
        problem: Some(problem),
        retained,
    };
    let disk = nearest_existing(directory).map_err(|source| MeasureError::Disk {
        directory: directory.to_owned(),
        source,
    });
    (output, disk)
}

/// The recordings would go to the disk of this directory. Only what is certainly
/// missing is skipped: something that cannot be reached can be a link or a mount
/// that leads to another disk.
fn nearest_existing(directory: &Path) -> io::Result<PathBuf> {
    for path in directory.ancestors() {
        match fs::metadata(path) {
            Ok(found) if found.is_dir() => return Ok(path.to_owned()),
            Ok(_) => return Err(io::ErrorKind::NotADirectory.into()),
            Err(error) => {
                let is_missing = error.kind() == io::ErrorKind::NotFound
                    // Otherwise this is a link that leads nowhere.
                    && fs::symlink_metadata(path).is_err();
                if !is_missing {
                    return Err(error);
                }
            }
        }
    }
    Err(io::ErrorKind::NotFound.into())
}
