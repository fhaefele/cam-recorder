//! `inspect`: what a recording or a session says about itself.

use crate::{ColorArgument, arguments, console};
use cam_recorder_events::{Failure, Outcome, Style};
use clap::Args;
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};

/// Show what a recording or session says about itself, without cameras
///
/// Reads settings, frame counts and evidence of losses. Images and checksums
/// are not read.
///
/// The exit code is 1 if something cannot be read, is damaged or contradicts
/// itself. A recording that is marked as invalid but is readable gives 0.
#[derive(Debug, Args)]
pub struct Arguments {
    /// A recording file or the directory of one session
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

/// A finished report about a recording or session.
trait InspectionReport {
    /// Whether something is unreadable, damaged or contradictory.
    fn has_errors(&self) -> bool;
    /// One JSON document that contains the fields of `outcome`.
    fn json(&self, outcome: Outcome) -> String;
    fn text(&self, style: Style) -> String;
}

/// Why there is no report. The path is a part of the text.
type Problem = String;

fn read_report(path: &Path) -> Result<Box<dyn InspectionReport>, Problem> {
    Err(not_available(path))
}

fn read_effective_toml(path: &Path) -> Result<String, Problem> {
    Err(not_available(path))
}

fn not_available(path: &Path) -> Problem {
    format!(
        "{}: this version cannot read recordings yet",
        path.display()
    )
}

pub(crate) fn run(arguments: &Arguments, program: &str) -> ExitCode {
    let Arguments {
        path,
        json,
        effective_toml,
        color: ColorArgument { color },
    } = arguments;
    let result = if *effective_toml {
        effective_toml_of(path)
    } else {
        read_report(path)
            .map(|report| present(&*report, *json, console::style(*color)))
            .map_err(|problem| (Outcome::InspectionFailed, problem))
    };
    match result {
        Ok((outcome, text)) => console::report(outcome, &text),
        Err((outcome, problem)) => {
            console::fail(&Failure::new(outcome, program, problem), *json, *color)
        }
    }
}

fn effective_toml_of(path: &Path) -> Result<(Outcome, String), (Outcome, Problem)> {
    if path.is_dir() {
        let problem = "--effective-toml requires one HDF5 file, not a directory";
        return Err((Outcome::UsageError, problem.into()));
    }
    read_effective_toml(path)
        .map(|text| (Outcome::Ok, text))
        .map_err(|problem| (Outcome::InspectionFailed, problem))
}

/// A report with errors is still printed, because it says what is wrong.
fn present(report: &dyn InspectionReport, json: bool, style: Style) -> (Outcome, String) {
    let outcome = if report.has_errors() {
        Outcome::InspectionFailed
    } else {
        Outcome::Ok
    };
    let text = if json {
        report.json(outcome)
    } else {
        report.text(style)
    };
    (outcome, text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Color;
    use cam_recorder_events::Role;

    struct Fake {
        errors: bool,
    }

    impl InspectionReport for Fake {
        fn has_errors(&self) -> bool {
            self.errors
        }

        fn json(&self, outcome: Outcome) -> String {
            outcome.code().into()
        }

        fn text(&self, style: Style) -> String {
            style.paint(Role::Section, "for people")
        }
    }

    #[test]
    fn a_report_with_errors_is_printed_and_fails() {
        let [plain, colored] = [Color::Never, Color::Always].map(console::style);
        let json = |errors| present(&Fake { errors }, true, colored);
        assert_eq!(json(false), (Outcome::Ok, "ok".into()));
        let failed = (Outcome::InspectionFailed, "inspection_failed".into());
        assert_eq!(json(true), failed);
        let text = present(&Fake { errors: true }, false, plain);
        assert_eq!(text, (Outcome::InspectionFailed, "for people".into()));
        let (_, text) = present(&Fake { errors: false }, false, colored);
        assert!(text.starts_with('\u{1b}') && text.contains("for people"));
    }
}
