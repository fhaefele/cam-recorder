//! `inspect`: what a recording says about itself.

use crate::{ColorArgument, arguments, console};
use cam_recorder_events::{Failure, Outcome};
use cam_recorder_recording::{
    Recording,
    report::{Report, safe},
};
use clap::Args;
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};

/// Show what a recording says about itself and whether it contradicts itself, without cameras
///
/// Reads settings, frame counts and evidence of losses, and finds every image
/// in the file. Samples and checksums are not read.
///
/// The exit code is 1 if the file cannot be read, is damaged or contradicts
/// itself. It is 0 for a recording that lost frames, that is unfinished or that
/// was not published. Read `published`, `recording.capture_complete` and
/// `recording.valid` in the JSON report to know that.
#[derive(Debug, Args)]
pub struct Arguments {
    /// A recording file
    #[arg(value_name = "PATH", value_parser = arguments::path())]
    path: PathBuf,
    /// Print one JSON report
    #[arg(long, conflicts_with = "effective_toml")]
    json: bool,
    /// Print the exact session TOML that is stored in the recording
    #[arg(long)]
    effective_toml: bool,
    #[command(flatten)]
    color: ColorArgument,
}

pub(crate) fn run(arguments: &Arguments, program: &str) -> ExitCode {
    let Arguments {
        path,
        json,
        effective_toml,
        color: ColorArgument { color },
    } = arguments;
    if *effective_toml {
        return match effective_toml_of(path) {
            Ok(text) => console::report(Outcome::Ok, &text),
            Err((outcome, problem)) => {
                console::fail(&Failure::new(outcome, program, problem), false, *color)
            }
        };
    }
    // One with errors is still printed, because it says what is wrong.
    let report = Report::new(path);
    let outcome = if report.has_errors() {
        Outcome::InspectionFailed
    } else {
        Outcome::Ok
    };
    let text = if *json {
        report.json(&outcome)
    } else {
        report.text()
    };
    console::report(outcome, &text)
}

fn effective_toml_of(path: &Path) -> Result<String, (Outcome, String)> {
    if path.is_dir() {
        let problem = "--effective-toml requires one HDF5 file, not a directory";
        return Err((Outcome::UsageError, problem.into()));
    }
    let failed = |problem: String| {
        let problem = safe(&format!("{}: {problem}", path.display()));
        (Outcome::InspectionFailed, problem)
    };
    let recording = Recording::open(path).map_err(|error| failed(error.to_string()))?;
    recording.effective_toml().map_err(failed)
}
