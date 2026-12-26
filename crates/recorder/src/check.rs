//! `check`: whether a session could be recorded now.

mod report;

use crate::{Cameras, session::load_session};
use cam_recorder_budget::{Available, Budget, ThisMachine};
use cam_recorder_cli::{ColorArgument, console, path};
use cam_recorder_config::LoadedSession;
use cam_recorder_events::{Failure, Outcome};
use cam_recorder_output::{OutputError, Retained, check_output};
use clap::Args;
use report::{Report, Resources};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fmt::Display,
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
        Ok((report.outcome(), text))
    });
    if arguments.verbose || !matches!(checked, Ok((Outcome::Ok, _))) {
        console::show_camera_output(&camera_output);
    }
    match checked {
        Ok((outcome, text)) => console::report(outcome, &text),
        Err(failure) => console::fail(&failure, arguments.json, color),
    }
}

fn check<'a>(
    session: &'a LoadedSession,
    cameras: &mut impl Cameras,
    camera_output: &mut String,
) -> Result<Report<'a>, Failure> {
    const INTERRUPTED: &str = "Configuration check interrupted before startup";
    let hardware = cameras
        .compare(session, camera_output)
        .map_err(|error| error.into_failure(INTERRUPTED))?;
    let directory = session.session.directory();
    let (output, existing) = try_output(directory)?;
    let available = Available::measure(&ThisMachine, &existing).map_err(failed)?;
    let budget =
        Budget::new(session.session.settings(), &hardware.buffer_counts).map_err(failed)?;
    Ok(Report {
        session,
        comparisons: hardware.comparisons,
        output,
        resources: Resources { budget, available },
    })
}

fn failed(reason: impl Display) -> Failure {
    let label = "Configuration check failed";
    Failure::new(Outcome::ResourcesUnavailable, label, reason)
}

/// Tries to store a file and also returns the closest directory that exists.
fn try_output(directory: &Path) -> Result<(Output, PathBuf), Failure> {
    match check_output(directory) {
        Ok(access) => {
            let output = Output {
                will_create: access.will_create,
                problem: None,
                retained: None,
            };
            Ok((output, access.probed))
        }
        Err(OutputError::Probe(error)) => {
            let retained = error.retained().find_map(|retained| match retained {
                Retained::At(path) => Some(path.display().to_string()),
                Retained::Unknown => None,
            });
            let output = Output {
                will_create: false,
                problem: Some(format!("Cannot prepare {}: {error}", directory.display())),
                retained,
            };
            let existing = directory.ancestors().find(|path| path.is_dir());
            Ok((output, existing.unwrap_or(directory).to_owned()))
        }
        Err(error @ (OutputError::Access { .. } | OutputError::Run { .. })) => Err(failed(error)),
    }
}
