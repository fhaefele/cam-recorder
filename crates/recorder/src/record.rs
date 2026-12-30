//! `record`: a recording session and its display.

mod budget;
mod connected;
mod live;
mod log;
mod preflight;
mod readback;
mod recovery;
mod startup;
mod tuning;

pub(crate) use connected::record as connected;
pub(crate) use connected::with_supervisor;

use crate::{
    Cameras, Controls, FinishedSession, RecordError, RecordProblem,
    session::{broken_timing, invalid, load_session},
};
use cam_recorder_cli::{ColorArgument, console, path};
use cam_recorder_config::LoadedSession;
use cam_recorder_events::{
    EventRenderer, Failure, RecordStatus, StatusStream, StatusTarget, Style, error_text,
};
use cam_recorder_requests::{Input, Keyboard, Step, StopSignals};
use clap::Args;
use std::{
    any::Any,
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::mpsc::Receiver,
    time::Duration,
};

/// Record segments with the cameras and settings of a session TOML
///
/// The terminal says when a Recording Trigger can be accepted. Press Ctrl+C to
/// finish accepted recordings and stop. Once the cameras close, the recorder
/// says how many recordings it is saving. Ctrl+C during that wait asks for
/// confirmation. To give up, wait at least one second after the last press and
/// press Ctrl+C again after the prompt. The command then fails and names the
/// unfinished recordings. SIGTERM and a closed terminal never give them up.
///
/// With auto_recovery enabled, a recoverable fault closes admission and
/// starts a fresh acquisition only after the outputs are safe. Openings are
/// at least 12 seconds apart. A recovery has one minute to start its last
/// attempt. A stop cancels recovery. Incomplete recordings remain incomplete.
///
/// Showing the status never delays the recording. If nobody reads the output,
/// the recording goes on and its exit code stays the same. At the end, stderr
/// says what failed, which recordings are not valid, and whether output was
/// lost. The file runtime.jsonl in the run directory has every event.
#[derive(Args)]
#[command(after_long_help = format!("{JSON_OUTPUT}\n\n{}", crate::session::CAPACITY_HELP))]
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
  If stderr did not take every message of the recorder itself, such as an internal error, the
  last one has the key `stderr_incomplete`. Lines of the camera library do not count for that.
  `run_directory` is null if the recorder removed an unused run after a routine stop.";

/// How long a stop waits to learn where the final event can go.
const GRACE: Duration = Duration::from_millis(250);

pub(crate) fn run(arguments: &Arguments, cameras: &mut impl Cameras) -> ExitCode {
    // This comes first, because a script that starts the recorder with `&` makes
    // it ignore Ctrl+C until then. Threads that start later also inherit how
    // they treat signals.
    let installed = StopSignals::install();
    // Disks and terminals can make all of these wait forever. This thread does
    // not, so that a stop ends the command whatever happens.
    let color = arguments.color.color;
    // Keep each setup thread as its writer. An immediate refusal can
    // otherwise finish before a second thread starts to deliver it.
    let output = Step::start_then("status-output", move || {
        let (stream, write) = StatusTarget::stdout().prepare();
        ((stream, console::style(color)), write)
    });
    let errors = Step::start_then("status-output", move || {
        let style = Style::for_stream(color.into(), &io::stderr());
        let (stream, write) = StatusTarget::stderr().prepare();
        ((stream, style), write)
    });
    let session = match &installed {
        Ok((signals, inputs)) => prepare_unless_stopped(&arguments.config, signals, inputs),
        Err(error) => Err(failed(format!("could not receive signals: {error}"))),
    };
    let signals = installed.as_ref().ok().map(|(signals, _)| signals);
    let (output, style) = look(output, signals);
    let (errors, error_style) = look(errors, signals);
    let mut status = if arguments.json {
        RecordStatus::json(output, errors)
    } else {
        let renderer = EventRenderer::new(style, arguments.verbose);
        RecordStatus::text(output, errors, renderer, error_style)
    };
    status.report_panics();
    let (signals, result) = match installed {
        Ok((signals, inputs)) => {
            let controls = Controls {
                signals: &signals,
                inputs,
            };
            let result = session
                .and_then(|session| contained(|| record(session, cameras, controls, &mut status)));
            (Some(signals), result)
        }
        Err(_) => (None, session.and(Ok(FinishedSession::default()))),
    };
    let outcome = match result {
        Ok(session) => status.finished(session.run_directory.as_deref(), &session.recordings),
        Err(failure) => status.failed(&failure),
    };
    status.close();
    // Whoever has read the last line may send a signal at once. It must not change
    // the exit code that the line names.
    if let Some(signals) = signals {
        signals.keep_until_exit(outcome.exit_code());
    }
    outcome.into()
}

/// What is known about a stream before a stop, or shortly after it.
fn look(
    step: io::Result<Step<(StatusStream, Style)>>,
    signals: Option<&StopSignals>,
) -> (StatusStream, Style) {
    let step = match step {
        Ok(step) => step,
        Err(error) => return (StatusStream::unavailable(error), Style::PLAIN),
    };
    let known = match signals {
        Some(signals) => match step.unless_stopped(signals) {
            Ok(known) => Some(known),
            Err(step) => step.within(GRACE),
        },
        None => step.within(GRACE),
    };
    known.unwrap_or_else(|| (StatusTarget::stalled().start(), Style::PLAIN))
}

fn failed(reason: String) -> Failure {
    RecordError::new(RecordProblem::Other, reason).into()
}

/// Turns a panic into a failure. Nothing that it left half done is used again,
/// except the status, which still has to say how the session ended.
fn contained<T, E: From<RecordError>>(work: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
    catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|panic| Err(panicked(&*panic).into()))
}

fn panicked(panic: &(dyn Any + Send)) -> RecordError {
    let text = panic.downcast_ref::<&str>().copied();
    let message = text.or_else(|| panic.downcast_ref::<String>().map(String::as_str));
    let message = message.unwrap_or("no message");
    RecordError::new(RecordProblem::Other, format!("internal error: {message}"))
}

fn prepare_unless_stopped(
    config: &Path,
    signals: &StopSignals,
    inputs: &Receiver<Input>,
) -> Result<LoadedSession, Failure> {
    let config = config.to_owned();
    let step = Step::start("session-file", move || contained(|| prepare(&config)));
    let step = step.map_err(|error| failed(format!("could not start a thread: {error}")))?;
    step.unless_stopped(signals)
        .unwrap_or_else(|_| Err(stopped(inputs)))
}

/// Why the command ends before the cameras are opened.
fn stopped(inputs: &Receiver<Input>) -> Failure {
    match inputs.try_recv() {
        Ok(Input::Failed(error)) => failed(error_text(&error)),
        // The signal that is on its way.
        _ => RecordError::new(RecordProblem::Interrupted, "").into(),
    }
}

/// What can fail or take long before the cameras are needed.
fn prepare(config: &Path) -> Result<LoadedSession, Failure> {
    let session = load_session(config)?;
    if let Some(failure) = broken_timing(&session) {
        return Err(failure);
    }
    if session.session.settings().recording.keyboard_enabled {
        // Better now than after the cameras were opened.
        Keyboard::check(io::stdin()).map_err(|error| invalid(error_text(&error), None))?;
    }
    Ok(session)
}

/// Opens no camera if the operator has already asked for a stop. A later one is
/// for the session.
fn record(
    session: LoadedSession,
    cameras: &mut impl Cameras,
    controls: Controls<'_>,
    status: &mut RecordStatus,
) -> Result<FinishedSession, Failure> {
    if controls.signals.is_stopping() {
        return Err(stopped(&controls.inputs));
    }
    Ok(cameras.record(session, controls, status)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HardwareFindings, Inventory, Searched};
    use cam_recorder_events::Outcome;
    use std::{fs, sync::mpsc};

    /// Only counts how often a session was started.
    #[derive(Default)]
    struct Counted(usize);

    impl Cameras for Counted {
        fn inventory(&mut self, _: &mut String, _: bool) -> Searched<Inventory> {
            unreachable!()
        }

        fn compare(
            &mut self,
            _: &LoadedSession,
            _: &mut String,
            _: bool,
        ) -> Searched<HardwareFindings> {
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
        let start = |is_stopped: bool| {
            let (signals, _late) = StopSignals::install().unwrap();
            if is_stopped {
                // The handler has run when this returns.
                // SAFETY: The signal is handled.
                unsafe { libc::raise(libc::SIGINT) };
            }
            // The thread that brings the signal here can take its time.
            let (_sender, inputs) = mpsc::channel();
            let controls = Controls {
                signals: &signals,
                inputs,
            };
            let mut cameras = Counted::default();
            let mut status = RecordStatus::json(StatusStream::disabled(), StatusStream::disabled());
            let session = load_session(&config).unwrap();
            let result = record(session, &mut cameras, controls, &mut status);
            (result.map_err(|failure| failure.outcome), cameras.0)
        };
        assert_eq!(start(true), (Err(Outcome::Interrupted), 0));
        assert_eq!(start(false), (Ok(FinishedSession::default()), 1));
    }
}
