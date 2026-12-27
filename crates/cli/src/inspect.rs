//! `inspect`: what a recording or a session says about itself.

use crate::{ColorArgument, arguments, console};
use cam_recorder_events::{Failure, Outcome};
use cam_recorder_recording::{
    Recording,
    report::{Report, safe},
};
use cam_recorder_run_report::RunReport;
use clap::Args;
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};

/// Show what a recording or a session says about itself and whether it contradicts itself, without cameras
///
/// Of a recording, reads settings, frame counts and evidence of losses, and
/// finds every image in the file. Samples and checksums are not read.
///
/// Of a session, compares its log with the recordings and settings in its
/// directory, and says what became of every request.
///
/// The exit code is 1 if something cannot be read, is damaged or contradicts
/// itself. It is 0 for a recording that lost frames, that is unfinished or that
/// was not published. Read `published`, `recording.capture_complete` and
/// `recording.valid` in the JSON report to know that.
///
/// For a session it is also 1 if a recording is missing or failed without a
/// file, or if a fault can concern one that calls itself valid. It is 0 for a
/// session that has no end yet, and for a directory without a `runtime.jsonl`,
/// which is not the directory of a session. Read `outcome` and `requests` in its
/// JSON report.
#[derive(Debug, Args)]
pub struct Arguments {
    /// A recording file, or the directory of one session
    #[arg(value_name = "PATH", value_parser = arguments::path())]
    path: PathBuf,
    /// Print one JSON report
    #[arg(long, conflicts_with = "effective_toml")]
    json: bool,
    /// Print the exact session TOML that is stored in a recording file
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
    if path.is_dir() {
        let report = RunReport::new(path);
        let has_errors = report.has_errors();
        show(*json, has_errors, |end| report.json(end), || report.text())
    } else {
        // A path that leads nowhere has a report too, which says so.
        let report = Report::new(path);
        let has_errors = report.has_errors();
        show(*json, has_errors, |end| report.json(end), || report.text())
    }
}

/// One with errors is still printed, because it says what is wrong.
fn show(
    json: bool,
    has_errors: bool,
    to_json: impl FnOnce(&Outcome) -> String,
    to_text: impl FnOnce() -> String,
) -> ExitCode {
    let outcome = if has_errors {
        Outcome::InspectionFailed
    } else {
        Outcome::Ok
    };
    let text = if json { to_json(&outcome) } else { to_text() };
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
