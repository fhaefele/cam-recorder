//! `record`: a recording session and its display.

use crate::{
    Cameras, FinishedSession,
    session::{invalid, load_session},
};
use cam_recorder_cli::{ColorArgument, console, path};
use cam_recorder_events::{EventRenderer, Failure, RecordStatus, StatusStream, Style};
use cam_recorder_requests::Keyboard;
use clap::Args;
use std::{io, path::PathBuf, process::ExitCode};

/// Record segments with the cameras and settings of a session TOML
///
/// The terminal says when a Recording Trigger can be accepted. Press Ctrl+C to
/// finish the recordings that were accepted and stop.
///
/// Showing the status never delays the recording. If nobody reads the output,
/// the recording goes on and its exit code stays the same. The file
/// runtime.jsonl in the run directory has every event.
#[derive(Args)]
#[command(after_long_help = JSON_OUTPUT)]
pub(crate) struct Arguments {
    /// The session TOML with all camera and recording settings
    #[arg(long, value_name = "PATH", value_parser = path())]
    config: PathBuf,
    /// Print events as JSON Lines while the session runs
    #[arg(long, conflicts_with = "verbose")]
    json: bool,
    /// Also show the applied settings
    #[arg(short, long)]
    verbose: bool,
    #[command(flatten)]
    color: ColorArgument,
}

const JSON_OUTPUT: &str = "\
Output with --json:
  Every line is one object. The last one is the event `finished` or `error` with the exit code.
  Without it the outcome is unknown, for example because the output was not read fast enough.
  An event that is too long for a pipe is shortened and has the key `details_omitted`.
  `run_directory` is null if nothing was requested, because the directory is then removed.";

pub(crate) fn run(arguments: &Arguments, cameras: &mut impl Cameras) -> ExitCode {
    let (output, errors) = (StatusStream::stdout(), StatusStream::stderr());
    let mut status = if arguments.json {
        RecordStatus::json(output, errors)
    } else {
        let color = arguments.color.color;
        let renderer = EventRenderer::new(console::style(color), arguments.verbose);
        let error_style = Style::for_stream(color.into(), &io::stderr());
        RecordStatus::text(output, errors, renderer, error_style)
    };
    let outcome = match record(arguments, cameras, &mut status) {
        Ok(session) => status.finished(
            session.summary,
            session.run_directory.as_deref(),
            &session.recordings,
        ),
        Err(failure) => status.failed(&failure),
    };
    status.close();
    outcome.into()
}

fn record(
    arguments: &Arguments,
    cameras: &mut impl Cameras,
    status: &mut RecordStatus,
) -> Result<FinishedSession, Failure> {
    let session = load_session(&arguments.config)?;
    if session.session.settings().recording.keyboard_enabled {
        // Better now than after the cameras were opened.
        Keyboard::check(io::stdin()).map_err(|error| invalid(error, None))?;
    }
    Ok(cameras.record(session, status)?)
}
