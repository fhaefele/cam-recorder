//! Printing the result of a command that ends afterwards.
//!
//! None of this panics or prints a backtrace if the output is closed. A reader
//! that closed the pipe has seen enough, so the command ends quietly with its
//! own exit code. A full disk is reported and never counts as success.
//!
//! Only help is wrapped to the width of a terminal. Other lines are left to the
//! terminal, so that a path can be copied in one piece and a resized window
//! shows them correctly.

use cam_recorder_events::{
    ColorChoice, Failure, Outcome, Style, camera_output, deliver_failure, deliver_report,
    write_text,
};
use std::{io, process::ExitCode};

pub fn report(outcome: Outcome, text: &str) -> ExitCode {
    let (mut output, mut errors) = (io::stdout(), io::stderr());
    deliver_report(outcome, text.as_bytes(), &mut output, &mut errors).into()
}

/// Reports a failure on stderr and, for `--json`, also as a document on stdout.
/// JSON output never has colour, also not on stderr.
pub fn fail(failure: &Failure, json: bool, color: impl Into<ColorChoice>) -> ExitCode {
    let color = if json {
        ColorChoice::Never
    } else {
        color.into()
    };
    let (mut output, mut errors) = (io::stdout(), io::stderr());
    let style = Style::for_stream(color, &errors);
    deliver_failure(failure, json, style, &mut output, &mut errors).into()
}

/// The style of a report for people on stdout.
pub fn style(color: impl Into<ColorChoice>) -> Style {
    Style::for_stream(color.into(), &io::stdout())
}

/// Shows on stderr what the camera program printed, line by line.
pub fn show_camera_output(text: &str) {
    if let Some(lines) = camera_output(text) {
        tell(&lines);
    }
}

/// Prints a line on stderr that is a help for people and decides nothing.
pub(crate) fn tell(line: &str) {
    let _ = write_text(&mut io::stderr(), format!("{line}\n").as_bytes());
}
