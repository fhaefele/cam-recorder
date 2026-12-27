use crate::outcome::{Failure, Outcome, deliver_failure, deliver_report};
use cam_recorder_recording::{
    Recording,
    report::{Report, safe},
};
use clap::Args;
use std::{io::Write, path::PathBuf, process::ExitCode};

/// Show what a recording says about itself and whether it contradicts itself.
///
/// Reads settings, frame counts and evidence of losses, and finds every image
/// in the file. Samples and checksums are not read.
///
/// The exit code is 1 if the file cannot be read, is damaged or contradicts
/// itself. It is 0 for a recording that lost frames, that is unfinished or that
/// was not published. Read `published`, `recording.capture_complete` and
/// `recording.valid` in the JSON report to know that.
#[derive(Args)]
pub(crate) struct Arguments {
    /// A recording file
    path: PathBuf,
    /// Print one JSON report
    #[arg(long, conflicts_with = "effective_toml")]
    json: bool,
    /// Print the exact session file that is embedded in the recording
    #[arg(long)]
    effective_toml: bool,
}

pub(crate) fn run(
    arguments: &Arguments,
    output: &mut impl Write,
    errors: &mut impl Write,
) -> ExitCode {
    if arguments.effective_toml {
        return match effective_toml(arguments) {
            Ok(text) => deliver_report(Outcome::Ok, text.as_bytes(), output, errors),
            Err(failure) => deliver_failure(&failure, false, output, errors),
        };
    }
    let report = Report::new(&arguments.path);
    let outcome = if report.has_errors() {
        Outcome::InspectionFailed
    } else {
        Outcome::Ok
    };
    let text = if arguments.json {
        report.json(&outcome)
    } else {
        report.text()
    };
    deliver_report(outcome, text.as_bytes(), output, errors)
}

fn effective_toml(arguments: &Arguments) -> Result<String, Failure> {
    let path = &arguments.path;
    if path.is_dir() {
        return Err(Failure {
            outcome: Outcome::UsageError,
            message: "--effective-toml requires one HDF5 file, not a directory".into(),
        });
    }
    let failed = |problem: String| Failure {
        outcome: Outcome::InspectionFailed,
        message: safe(&format!("{}: {problem}", path.display())),
    };
    let recording = Recording::open(path).map_err(|error| failed(error.to_string()))?;
    recording.effective_toml().map_err(failed)
}
