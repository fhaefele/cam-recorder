//! `check`: whether a session could be recorded now.

mod compare;
mod report;
mod required;

pub(crate) use compare::{compare, compare_for_record, requested_buffers};
pub use required::required_comparisons;

use crate::{
    Cameras, Searched,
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

/// Check whether a session could be recorded now
///
/// Compares the session TOML with the connected hardware, memory, disk space
/// and access to the recording directory. No camera is started and none of its
/// settings is written.
///
/// But looking at the cameras opens the frame grabber, which stops its pulses,
/// sets its outputs to ground and resets its trigger settings. An exposure below
/// 121 us can be 121 us afterwards.
///
/// So the check is refused while any other program has the frame grabber open, such
/// as another recorder or a tool of Basler.
///
/// With matching image settings and exposure, the camera reports its current
/// maximum rate. This can include a camera rate limit. Otherwise the rate is
/// estimated. `record` checks the applied settings again during setup.
///
/// Checks the transfer clocks and samples the high reference on Front GPI1.
/// The trigger input, acknowledgement output and terminal still need to
/// be checked when recording.
#[derive(Args)]
#[command(after_long_help = crate::session::CAPACITY_HELP)]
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
    /// Whether `actual` was calculated and not reported by the hardware.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub estimated: bool,
    /// Why it does not fit and what helps, or what is still open although it fits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl Comparison {
    /// One without a unit or a note.
    pub fn new(
        name: impl Into<String>,
        expected: impl Into<Value>,
        actual: impl Into<Value>,
        passed: bool,
    ) -> Self {
        Self {
            name: name.into(),
            expected: expected.into(),
            actual: actual.into(),
            passed,
            exclusive_minimum: None,
            unit: None,
            estimated: false,
            note: None,
        }
    }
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
        let report = check(&session, cameras, &mut camera_output, arguments.verbose)?;
        let text = if arguments.json {
            report.json()
        } else {
            report.text(arguments.verbose, console::style(color))
        };
        Ok((report.outcome(), text, report.problem()))
    });
    console::show_camera_output(
        &camera_output,
        arguments.verbose,
        !matches!(checked, Ok((Outcome::Ok, ..))),
    );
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
    verbose: bool,
) -> Result<Report<'a>, Failure> {
    const INTERRUPTED: &str = "Configuration check interrupted before startup";
    // A disk can take long, so it comes before anything that has to be told about the outputs.
    let (output, disk) = try_output(session.session.directory());
    let compared = Searched::wait_for(INTERRUPTED, || {
        cameras.compare(session, camera_output, verbose)
    });
    let (hardware, outputs, search_failure) = match compared {
        Ok(report) => (report.data, report.outputs, report.failure),
        Err(failure) if failure.outcome == Outcome::Interrupted => return Err(failure),
        // Everything else can still be checked.
        Err(failure) => (HardwareFindings::default(), None, Some(failure)),
    };
    let settings = session.session.settings();
    Ok(Report {
        session,
        resources: Resources::new(
            settings,
            &hardware.buffer_counts,
            &ThisMachine,
            disk,
            file_size_limit(),
            cam_recorder_preview::memory_headroom,
        ),
        broken_timing: broken_timing(session),
        comparisons: hardware.comparisons,
        search_failure,
        outputs,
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

#[cfg(test)]
mod tests;
