//! The boundary between the commands and the work with cameras.

use crate::{HardwareFindings, Inventory, hardware::unknown_outputs};
use cam_recorder_config::LoadedSession;
use cam_recorder_events::{Diagnostic, Failure, Outcome, RecordStatus, error_text, write_text};
use cam_recorder_requests::{Input, StopSignals};
use std::{
    io,
    sync::mpsc::{self, Receiver},
    thread,
};

/// What the commands need from the cameras.
///
/// The camera process prints lines of the vendor library. An implementation
/// adds them to `camera_output` or passes them to
/// [`RecordStatus::camera_output`]. The commands show them on stderr and never
/// on stdout. Unless verbose, include only recent diagnostics from each process.
pub trait Cameras {
    /// Finds the frame grabber and its cameras. A frame grabber without cameras is
    /// a success.
    ///
    /// This writes no setting of a camera, but it has to open the frame grabber.
    /// That stops its pulses, sets its outputs to ground and resets its trigger
    /// settings. Some cameras lose a very short exposure by it.
    ///
    /// Signals do not end the process meanwhile, so that it can give the frame
    /// grabber back. The caller notices them afterwards.
    fn inventory(&mut self, camera_output: &mut String, verbose: bool) -> Searched<Inventory>;

    /// Returns only what identifies the board and its cameras. The same rules
    /// about outputs and interruptions apply as for [`Self::inventory`].
    fn identities(&mut self, camera_output: &mut String) -> Searched<Inventory> {
        self.inventory(camera_output, false)
    }

    /// Compares the connected hardware with the session, after a search like that
    /// of [`Self::inventory`]. A difference is a part of the findings, not an error.
    fn compare(
        &mut self,
        session: &LoadedSession,
        camera_output: &mut String,
        verbose: bool,
    ) -> Searched<HardwareFindings>;

    /// Records until the operator or a failure ends the session, and passes the
    /// events to `status` in the order of the session log.
    ///
    /// The session file is valid, its timing limits are met, and if it enables
    /// the keyboard, standard input is a terminal.
    ///
    /// The status never waits for its reader and reports no failure. It must get
    /// every event of the session log, because the events decide the outcome of
    /// a session that did not fail. Only what they prove is a success. See
    /// [what a recorder has to write](cam_recorder_events#what-a-recorder-has-to-write)
    /// and [`RecordStatus::finished`] for what else has to agree.
    ///
    /// Only this can end the command from now on, so it must read
    /// [`Controls::inputs`] during every wait, from the first one on. If a
    /// keyboard was opened, close it before this
    /// returns. A terminal that cannot be restored, for example because it has
    /// stalled, is no reason to call the recordings failed.
    ///
    /// A panic in here becomes a failure, after everything on the stack was
    /// dropped. One in another thread is only reported on stderr, so a thread
    /// that was joined must be checked for it. The line on stderr has no
    /// backtrace, whatever `RUST_BACKTRACE` says. A panic in a function that C
    /// calls ends the process, see [`RecordStatus::report_panics`].
    fn record(
        &mut self,
        session: LoadedSession,
        controls: Controls<'_>,
        status: &mut RecordStatus,
    ) -> Result<FinishedSession, RecordError>;
}

/// How the operator controls a session.
///
/// The command keeps the signals until the process ends, so that Ctrl+C pressed
/// twice neither cuts off the outcome nor changes the exit code.
pub struct Controls<'a> {
    /// For [`Keyboard::open`](cam_recorder_requests::Keyboard::open).
    pub signals: &'a StopSignals,
    /// What the signals and a keyboard send.
    ///
    /// Ctrl+C, SIGTERM and SIGHUP have no other effect than an input here. So
    /// this must be read during every wait, also while cameras are searched and
    /// opened, and a call that can block belongs in a
    /// [`Step`](cam_recorder_requests::Step), which ends the wait. A session
    /// that does not do so, or that drops the receiver early, can only be ended
    /// with SIGQUIT or SIGKILL. A stop can be waiting here from the start.
    pub inputs: Receiver<Input>,
}

/// A session that stopped without an error. Its recordings can still be invalid.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FinishedSession {
    /// That of `session-start`. Nothing if the directory was removed because no
    /// request was accepted.
    pub run_directory: Option<String>,
    /// The valid and invalid recordings in the order of their acceptance, with
    /// the paths from the events.
    pub recordings: Vec<String>,
}

/// What a search for hardware has reached.
#[derive(Clone, Debug, PartialEq)]
pub struct Searched<T> {
    pub found: Result<T, DiscoveryError>,
    /// A complete answer received before the failure in `found`. Only `list`
    /// and `check` can show this, and only alongside the failure.
    pub display_only: Option<T>,
    /// Why outputs of the frame grabber may still be on, and what to do. Nothing if they
    /// are known to be off.
    pub outputs: Option<String>,
}

/// What list and check can show after the search has ended.
#[derive(Debug)]
pub(crate) struct SearchReport<T> {
    pub data: T,
    pub outputs: Option<String>,
    pub failure: Option<Failure>,
}

impl<T> Searched<T> {
    pub(crate) fn map<U>(self, mut change: impl FnMut(T) -> U) -> Searched<U> {
        Searched {
            found: self.found.map(&mut change),
            display_only: self.display_only.map(change),
            outputs: self.outputs,
        }
    }

    /// Searches while signals do not end the process. Afterwards one of them has the same
    /// result as an interruption that the search itself noticed. `interrupted` says what the
    /// operator interrupted.
    ///
    /// A report can contain a failure if we have data to show alongside it.
    pub(crate) fn wait_for(
        interrupted: &str,
        search: impl FnOnce() -> Self,
    ) -> Result<SearchReport<T>, Failure> {
        let (signals, inputs) = StopSignals::install().map_err(|error| no_signals(&error))?;
        let (sender, stop) = mpsc::channel();
        let notice = thread::Builder::new()
            .name("search-stop".into())
            .spawn(move || announce_stop(inputs, sender))
            .map_err(|error| no_signals(&error))?;

        let Self {
            found,
            outputs,
            display_only,
        } = search();
        let stopping = signals.is_stopping();
        let (error, search_error) = if stopping {
            let stop = match stop.recv() {
                Ok(Input::Failed(error)) => DiscoveryError::Failed(error_text(&error)),
                _ => DiscoveryError::Interrupted,
            };
            let reason = match found {
                Err(DiscoveryError::Failed(reason)) => Some(reason),
                _ => None,
            };
            (stop, reason)
        } else {
            match found {
                Ok(data) => {
                    return Ok(SearchReport {
                        data,
                        outputs,
                        failure: None,
                    });
                }
                Err(error) => (error, None),
            }
        };
        let mut failure = error.into_failure(interrupted);
        let reasons = failure
            .reason
            .into_iter()
            .chain(search_error)
            .chain(outputs);
        let reasons: Vec<_> = reasons.collect();
        failure.reason = (!reasons.is_empty()).then(|| reasons.join("; "));
        // Another Ctrl+C must not cut off what is said now.
        if failure.outcome == Outcome::Interrupted {
            signals.keep_until_exit(failure.outcome.exit_code());
        }
        if stopping {
            let _ = notice.join();
        } else if failure.outcome != Outcome::Interrupted
            && let Some(data) = display_only
        {
            // The failure already includes any warning about the outputs.
            return Ok(SearchReport {
                data,
                outputs: None,
                failure: Some(failure),
            });
        }
        Err(failure)
    }
}

pub(crate) const ENDING_SEARCH: &str =
    "Ending the hardware search. Waiting for the frame grabber to be released.";

/// The search must finish even when the operator interrupts it. Forward the
/// input before writing anything so a stalled stderr cannot delay the exit timer.
fn announce_stop(inputs: Receiver<Input>, stop: mpsc::Sender<Input>) {
    let Ok(input) = inputs.recv() else {
        return;
    };
    let interrupted = matches!(input, Input::Stop(_));
    if stop.send(input).is_ok() && interrupted {
        let line = format!("{ENDING_SEARCH}\n");
        let _ = write_text(&mut io::stderr(), line.as_bytes());
    }
}

/// The problem if the hardware was found, but its outputs may still be on.
pub(crate) fn unsafe_outputs(outputs: String) -> Failure {
    let label = "Outputs of the frame grabber";
    Failure::new(Outcome::HardwareUnavailable, label, outputs)
}

fn no_signals(error: &io::Error) -> Failure {
    let reason = format!(
        "could not receive signals: {}; {}",
        error_text(error),
        unknown_outputs()
    );
    DiscoveryError::Failed(reason).into_failure("")
}

/// Why the connected hardware is not known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiscoveryError {
    Failed(String),
    /// The operator pressed Ctrl+C.
    Interrupted,
}

impl DiscoveryError {
    /// `interrupted` says what the operator interrupted.
    pub(crate) fn into_failure(self, interrupted: &str) -> Failure {
        match self {
            Self::Failed(reason) => Failure::new(
                Outcome::DiscoveryFailed,
                "Hardware discovery failed",
                reason,
            ),
            Self::Interrupted => without_reason(Outcome::Interrupted, interrupted),
        }
    }
}

/// Why a session could not start or ended early.
#[derive(Clone, Debug, PartialEq)]
pub struct RecordError {
    pub problem: RecordProblem,
    /// Empty if there is nothing to add, for example after Ctrl+C. For the
    /// causes of an error, use [`error_text`](cam_recorder_events::error_text).
    pub reason: String,
    pub diagnostic: Option<Diagnostic>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordProblem {
    /// Something in the session TOML that only the start of a session shows.
    Configuration,
    Discovery,
    /// Cameras are missing or do not take their settings, or the state of the
    /// acknowledgement output is unknown.
    Hardware,
    /// The hardware failed after it was ready to record, also while it was closed.
    HardwareFault,
    /// Ctrl+C before the first request could be accepted.
    Interrupted,
    /// Acquisition failed, or its recovery did.
    Acquisition,
    /// Too little memory or disk space, or an output that is not writable.
    Resources,
    /// A recording could not be written, verified or put in place.
    Publication,
    Other,
}

impl RecordError {
    pub fn new(problem: RecordProblem, reason: impl Into<String>) -> Self {
        Self {
            problem,
            reason: reason.into(),
            diagnostic: None,
        }
    }
}

impl From<DiscoveryError> for RecordError {
    fn from(error: DiscoveryError) -> Self {
        match error {
            DiscoveryError::Failed(reason) => Self::new(RecordProblem::Discovery, reason),
            DiscoveryError::Interrupted => Self::new(RecordProblem::Interrupted, ""),
        }
    }
}

impl From<RecordError> for Failure {
    fn from(error: RecordError) -> Self {
        const FAILED: &str = "Recording failed";
        let (outcome, label) = match error.problem {
            RecordProblem::Configuration => {
                (Outcome::InvalidConfiguration, "Invalid configuration")
            }
            RecordProblem::Discovery => (Outcome::DiscoveryFailed, "Hardware discovery failed"),
            RecordProblem::Hardware => (
                Outcome::HardwareUnavailable,
                "Hardware initialization failed",
            ),
            RecordProblem::HardwareFault => (Outcome::HardwareUnavailable, FAILED),
            RecordProblem::Interrupted => (
                Outcome::Interrupted,
                "Recording interrupted before startup completed",
            ),
            RecordProblem::Acquisition => (Outcome::AcquisitionFailed, FAILED),
            RecordProblem::Resources => (Outcome::ResourcesUnavailable, FAILED),
            RecordProblem::Publication => (Outcome::PublicationFailed, FAILED),
            RecordProblem::Other => (Outcome::RecordingFailed, FAILED),
        };
        Self {
            reason: Some(error.reason).filter(|reason| !reason.is_empty()),
            diagnostic: error.diagnostic,
            ..without_reason(outcome, label)
        }
    }
}

fn without_reason(outcome: Outcome, label: &str) -> Failure {
    Failure {
        outcome,
        label: label.into(),
        reason: None,
        diagnostic: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interruption_reports_progress_and_keeps_the_search_failure() {
        use std::{
            env,
            io::{BufRead, BufReader, Read, Write},
            process::{Command, Stdio},
        };

        // Keep the signal handlers in their own process. The search cannot end
        // until the parent has seen the notice on stderr.
        const CHILD: &str = "TEST_SEARCH_INTERRUPTION";
        if env::var_os(CHILD).is_some() {
            let failure = Searched::<()>::wait_for("Search interrupted", || {
                // SAFETY: The signal handler is installed for the search.
                unsafe { libc::raise(libc::SIGINT) };
                io::stdin().read_exact(&mut [0]).unwrap();
                Searched {
                    found: Err(DiscoveryError::Failed("camera did not answer".into())),
                    display_only: Some(()),
                    outputs: Some("pulses may still be on".into()),
                }
            })
            .unwrap_err();
            assert_eq!(failure.outcome, Outcome::Interrupted);
            let reason = failure.reason.unwrap();
            assert!(reason.contains("camera did not answer"), "{reason}");
            assert!(reason.contains("pulses may still be on"), "{reason}");
            return;
        }

        let mut child = Command::new("timeout")
            .args(["--signal=KILL", "15"])
            .arg(env::current_exe().unwrap())
            .args([
                "--exact",
                "cameras::tests::interruption_reports_progress_and_keeps_the_search_failure",
            ])
            .env(CHILD, "1")
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut notice = String::new();
        BufReader::new(child.stderr.take().unwrap())
            .read_line(&mut notice)
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(b"!");
        let status = child.wait().unwrap();
        assert!(notice.contains("Ending the hardware search"), "{notice}");
        assert!(status.success(), "{status}");
    }

    #[test]
    fn every_failure_has_its_documented_outcome_and_text() {
        use RecordProblem as Problem;
        for (problem, outcome, text) in [
            (
                Problem::Configuration,
                Outcome::InvalidConfiguration,
                "Invalid configuration: why",
            ),
            (
                Problem::Discovery,
                Outcome::DiscoveryFailed,
                "Hardware discovery failed: why",
            ),
            (
                Problem::Hardware,
                Outcome::HardwareUnavailable,
                "Hardware initialization failed: why",
            ),
            (
                Problem::HardwareFault,
                Outcome::HardwareUnavailable,
                "Recording failed: why",
            ),
            (
                Problem::Acquisition,
                Outcome::AcquisitionFailed,
                "Recording failed: why",
            ),
            (
                Problem::Resources,
                Outcome::ResourcesUnavailable,
                "Recording failed: why",
            ),
            (
                Problem::Publication,
                Outcome::PublicationFailed,
                "Recording failed: why",
            ),
            (
                Problem::Other,
                Outcome::RecordingFailed,
                "Recording failed: why",
            ),
        ] {
            let failure = Failure::from(RecordError::new(problem, "why"));
            assert_eq!(failure.outcome, outcome);
            assert_eq!(failure.to_string(), text);
        }
        let interrupted = Failure::from(RecordError::from(DiscoveryError::Interrupted));
        assert_eq!(interrupted.outcome, Outcome::Interrupted);
        assert_eq!(
            interrupted.to_string(),
            "Recording interrupted before startup completed"
        );
    }
}
