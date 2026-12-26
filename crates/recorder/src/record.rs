//! `record`: a recording session and its display.

use crate::{
    Cameras, Controls, FinishedSession, RecordError, RecordProblem,
    session::{invalid, load_session},
};
use cam_recorder_cli::{ColorArgument, console, path};
use cam_recorder_config::LoadedSession;
use cam_recorder_events::{EventRenderer, Failure, RecordStatus, StatusTarget, Style, error_text};
use cam_recorder_requests::{Input, Keyboard, StopSignals};
use clap::Args;
use std::{
    any::Any,
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    process::ExitCode,
};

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
  Without it the outcome is unknown, for example because the output was not read fast enough,
  or because Ctrl+C came while the session TOML was read.
  An event that is too long for a pipe is shortened and has the key `details_omitted`.
  `run_directory` is null if nothing was requested, because the directory is then removed.";

pub(crate) fn run(arguments: &Arguments, cameras: &mut impl Cameras) -> ExitCode {
    // Until the signals are taken over, Ctrl+C ends the process at once. Nothing
    // is recorded yet, and a stalled disk would keep us from looking for a stop.
    let session = contained(|| prepare(arguments));
    // Threads that start later inherit how they treat signals from this one.
    let stop = StopSignals::install();
    let (output, errors) = (
        StatusTarget::stdout().start(),
        StatusTarget::stderr().start(),
    );
    let mut status = if arguments.json {
        RecordStatus::json(output, errors)
    } else {
        let color = arguments.color.color;
        let renderer = EventRenderer::new(console::style(color), arguments.verbose);
        let error_style = Style::for_stream(color.into(), &io::stderr());
        RecordStatus::text(output, errors, renderer, error_style)
    };
    status.report_panics();
    let (signals, result) = match stop {
        Ok((signals, inputs)) => {
            let controls = Controls {
                signals: &signals,
                inputs,
            };
            let result = session
                .and_then(|session| contained(|| record(session, cameras, controls, &mut status)));
            (Some(signals), result)
        }
        Err(error) => {
            let reason = format!("could not receive signals: {error}");
            (None, Err(failed(reason)))
        }
    };
    let outcome = match result {
        Ok(session) => status.finished(session.run_directory.as_deref(), &session.recordings),
        Err(failure) => status.failed(&failure),
    };
    status.close();
    // Before this, Ctrl+C would have cut off the last line.
    drop(signals);
    outcome.into()
}

fn failed(reason: String) -> Failure {
    RecordError::new(RecordProblem::Other, reason).into()
}

/// Turns a panic into a failure. Nothing that it left half done is used again,
/// except the status, which still has to say how the session ended.
fn contained<T>(work: impl FnOnce() -> Result<T, Failure>) -> Result<T, Failure> {
    catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|panic| Err(panicked(&*panic)))
}

fn panicked(panic: &(dyn Any + Send)) -> Failure {
    let text = panic.downcast_ref::<&str>().copied();
    let message = text.or_else(|| panic.downcast_ref::<String>().map(String::as_str));
    let message = message.unwrap_or("no message");
    failed(format!("internal error: {message}"))
}

/// What can fail or take long before the cameras are needed.
fn prepare(arguments: &Arguments) -> Result<LoadedSession, Failure> {
    let session = load_session(&arguments.config)?;
    if session.session.settings().recording.keyboard_enabled {
        // Better now than after the cameras were opened.
        Keyboard::check(io::stdin()).map_err(|error| invalid(error_text(&error), None))?;
    }
    Ok(session)
}

/// Opens no camera if the operator has already asked for a stop. A later one is
/// for the session, which reads the inputs from here on.
fn record(
    session: LoadedSession,
    cameras: &mut impl Cameras,
    controls: Controls<'_>,
    status: &mut RecordStatus,
) -> Result<FinishedSession, Failure> {
    match controls.inputs.try_recv() {
        Ok(Input::Stop(_)) => Err(RecordError::new(RecordProblem::Interrupted, "").into()),
        Ok(Input::Failed(error)) => Err(failed(error_text(&error))),
        // Without a keyboard there are no requests.
        Ok(Input::Request(_)) | Err(_) => Ok(cameras.record(session, controls, status)?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DiscoveryError, HardwareFindings, Inventory};
    use cam_recorder_events::Outcome;
    use cam_recorder_events::StatusStream;
    use cam_recorder_requests::{MonotonicNanos, StopCause, StopRequest};
    use std::{fs, sync::mpsc};

    /// Only counts how often a session was started.
    #[derive(Default)]
    struct Counted(usize);

    impl Cameras for Counted {
        fn inventory(&mut self, _: &mut String) -> Result<Inventory, DiscoveryError> {
            unreachable!()
        }

        fn compare(
            &mut self,
            _: &LoadedSession,
            _: &mut String,
        ) -> Result<HardwareFindings, DiscoveryError> {
            unreachable!()
        }

        fn record(
            &mut self,
            _: LoadedSession,
            _: Controls<'_>,
            _: &mut RecordStatus,
        ) -> Result<FinishedSession, RecordError> {
            self.0 += 1;
            Ok(FinishedSession::default())
        }
    }

    #[test]
    fn a_stop_before_the_cameras_are_opened_leaves_them_alone() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("session.toml");
        let content = "schema_version = 2\n\
            [hardware]\nboard_serial = \"board-7\"\nframe_rate_hz = 125\npulse_width_us = 12\n\
            [camera]\nroi = [16, 32, 800, 600]\n\
            [camera1]\nhardware_id = \"cam-left\"\n[camera2]\nhardware_id = \"cam-right\"\n\
            [recording]\ndirectory = \"recordings\"\nfilename = \"clip-<recording:04>\"\n\
            keyboard_enabled = false\nfront_gpio_enabled = true\n\
            pre_trigger_frames = 40\npost_trigger_frames = 85\nrecording_capacity = 1\n";
        fs::write(&config, content).unwrap();
        let (signals, _) = StopSignals::install().unwrap();
        let mut status = RecordStatus::json(StatusStream::disabled(), StatusStream::disabled());
        let mut start = |waiting: Option<Input>| {
            let (sender, inputs) = mpsc::channel();
            if let Some(input) = waiting {
                sender.send(input).unwrap();
            }
            let controls = Controls {
                signals: &signals,
                inputs,
            };
            let mut cameras = Counted::default();
            let session = load_session(&config).unwrap();
            let result = record(session, &mut cameras, controls, &mut status);
            (result.map_err(|failure| failure.outcome), cameras.0)
        };
        let stop = Input::Stop(StopRequest {
            cause: StopCause::CtrlC,
            detected: MonotonicNanos::now(),
        });
        let lost = Input::Failed(io::Error::other("no signals"));
        assert_eq!(start(Some(stop)), (Err(Outcome::Interrupted), 0));
        assert_eq!(start(Some(lost)), (Err(Outcome::RecordingFailed), 0));
        assert_eq!(start(None), (Ok(FinishedSession::default()), 1));
    }
}
