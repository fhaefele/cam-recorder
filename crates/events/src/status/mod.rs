//! The view of a running recording on stdout and stderr.

mod panics;
mod render;
mod shorten;
mod stream;

pub use panics::PanicReports;
pub use render::EventRenderer;
pub use stream::StatusStream;

use crate::{
    Event, EventBody, Failure, FrameLoss, Outcome, RecordingSummary, Style,
    camera_output::{CameraLines, cut},
    json, report,
};
use serde::Serialize;

/// Much more than a reason needs. A longer one would not fit into the queue, and
/// the reader would get none.
const FAILURE_CHARS: usize = 10_000;

/// Shows the events of `cam-recorder record`, either as text for people or as
/// JSON Lines for a client.
///
/// No method waits for the reader or reports a failure, because the recording
/// must not depend on its display. See [`StatusStream`].
///
/// The caller passes the events in the order of the session log.
pub struct RecordStatus {
    form: Form,
    output: StatusStream,
    errors: StatusStream,
    error_style: Style,
    /// The totals from the end of the session, for a final error.
    summary: Option<RecordingSummary>,
}

enum Form {
    Text(EventRenderer),
    /// Whether a keyboard or GPIO request can be made at all.
    Json {
        inputs_enabled: bool,
    },
}

/// The last line for a client. It is not in the session log.
#[derive(Serialize)]
struct FinalEvent<'a> {
    event: &'static str,
    event_version: u64,
    #[serde(flatten)]
    outcome: Outcome,
    #[serde(flatten)]
    details: FinalDetails<'a>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum FinalDetails<'a> {
    Finished {
        run_directory: Option<&'a str>,
        artifact_paths: &'a [String],
        summary: RecordingSummary,
    },
    Error {
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        diagnostic: Option<&'a crate::Diagnostic>,
        #[serde(skip_serializing_if = "Option::is_none")]
        summary: Option<RecordingSummary>,
        /// Only for wrong arguments, which every other command reports here.
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<Message>,
    },
}

#[derive(Serialize)]
struct Message {
    message: String,
}

/// The only line that `record --json` prints if its arguments are wrong.
///
/// It has the message twice: where a reader of the stream looks for it, and
/// where the other commands have it. Nothing is recorded yet, so it may wait
/// for its reader and is not shortened.
pub fn usage_error_event(failure: &Failure) -> String {
    let message = failure.to_string();
    let mut line = json::line(&FinalEvent {
        event: "error",
        event_version: Event::VERSION,
        outcome: failure.outcome,
        details: FinalDetails::Error {
            message: message.clone(),
            diagnostic: failure.diagnostic.as_ref(),
            summary: None,
            error: Some(Message { message }),
        },
    });
    line.push('\n');
    line
}

impl RecordStatus {
    pub fn text(
        output: StatusStream,
        errors: StatusStream,
        renderer: EventRenderer,
        error_style: Style,
    ) -> Self {
        Self::new(Form::Text(renderer), output, errors, error_style)
    }

    /// The stream for `--json`. It never has colour, also not on stderr.
    pub fn json(output: StatusStream, errors: StatusStream) -> Self {
        let form = Form::Json {
            inputs_enabled: false,
        };
        Self::new(form, output, errors, Style::PLAIN)
    }

    fn new(form: Form, output: StatusStream, errors: StatusStream, error_style: Style) -> Self {
        Self {
            form,
            output,
            errors,
            error_style,
            summary: None,
        }
    }

    pub fn event(&mut self, event: &Event) {
        if let EventBody::ShutdownComplete(shutdown) = &event.body {
            self.summary = Some(shutdown.summary);
        }
        match &mut self.form {
            Form::Text(renderer) => {
                if let Some(text) = renderer.render(event) {
                    self.output.send_text(text);
                }
            }
            Form::Json { inputs_enabled } => {
                if let EventBody::Startup(startup) = &event.body {
                    *inputs_enabled =
                        startup.keyboard_binding.is_some() || startup.front_gpio_enabled;
                }
                if is_streamed(&event.body, *inputs_enabled) {
                    self.output.send_json(&event.encoded(), "");
                }
            }
        }
    }

    /// Reports a session that stopped without an error, and returns its outcome.
    /// Its totals are those of the event `shutdown-complete`. Without that event
    /// the session has not stopped properly, which is a failure.
    ///
    /// `artifact_paths` are the valid and invalid recordings in the order of
    /// their acceptance. `run_directory` is `None` if the directory was removed
    /// because nothing was requested.
    ///
    /// If a recording is not valid, stderr says so too, because the reader of
    /// stdout may be gone.
    pub fn finished(&mut self, run_directory: Option<&str>, artifact_paths: &[String]) -> Outcome {
        let Some(summary) = self.summary else {
            let reason = "the session ended without its totals";
            return self.failed(&Failure::new(
                Outcome::RecordingFailed,
                "Recording failed",
                reason,
            ));
        };
        let outcome = Outcome::of_session(&summary);
        match &self.form {
            Form::Text(renderer) => {
                let mut text = renderer.summary(&summary);
                if run_directory.is_none() {
                    text.push_str("\nNo run directory retained.");
                }
                self.output.send_text(text);
            }
            Form::Json { .. } => self.send_final(
                "finished",
                outcome,
                FinalDetails::Finished {
                    run_directory,
                    artifact_paths,
                    summary,
                },
                "",
            ),
        }
        if let Some(failure) = incomplete_success(outcome, &summary) {
            self.send_failure(&failure);
        }
        outcome
    }

    /// Reports a session that ended with an error, and returns its outcome. A
    /// label or reason of more than 10000 characters is cut.
    pub fn failed(&mut self, failure: &Failure) -> Outcome {
        let failure = &Failure {
            outcome: failure.outcome,
            label: cut(&failure.label, FAILURE_CHARS).into_owned(),
            reason: failure
                .reason
                .as_ref()
                .map(|reason| cut(reason, FAILURE_CHARS).into_owned()),
            diagnostic: failure.diagnostic.clone(),
        };
        let summary = self
            .summary
            .filter(|summary| summary.accepted() > 0 || summary.rejected > 0);
        match (&self.form, summary) {
            (Form::Text(renderer), Some(summary)) => {
                self.output.send_text(renderer.summary(&summary));
            }
            (Form::Text(_), None) => {}
            (Form::Json { .. }, summary) => self.send_final(
                "error",
                failure.outcome,
                FinalDetails::Error {
                    message: failure.to_string(),
                    diagnostic: failure.diagnostic.as_ref(),
                    summary,
                    error: None,
                },
                &failure.label,
            ),
        }
        self.send_failure(failure);
        failure.outcome
    }

    fn send_failure(&self, failure: &Failure) {
        self.errors
            .send_text(report::failure_line(failure, self.error_style));
    }

    /// Shows on stderr what the camera program printed. The camera library
    /// writes there whatever it likes, so this never reaches stdout. It is not
    /// in the session log either, whose readers know every kind of line.
    ///
    /// If stderr is not read in time, these lines are left out first.
    pub fn camera_output(&mut self, text: &str) {
        let CameraLines { omitted, shown } = CameraLines::of(text);
        if omitted > 0 {
            self.errors.leave_out(omitted);
        }
        for line in shown {
            self.errors.send_extra(line);
        }
    }

    /// Sends the panics of all threads to stderr like every other line, as long
    /// as the result exists. No thread then waits long for a reader to fail. See
    /// [`PanicReports`] for what this cannot do.
    pub fn report_panics(&self) -> PanicReports {
        PanicReports::start(self.errors.share())
    }

    /// Gives the readers at most 0.25 seconds each to take the rest.
    pub fn close(self) {
        self.output.close();
        self.errors.close();
    }

    fn send_final(
        &self,
        event: &'static str,
        outcome: Outcome,
        details: FinalDetails,
        label: &str,
    ) {
        let event = FinalEvent {
            event,
            event_version: Event::VERSION,
            outcome,
            details,
        };
        self.output.send_json(&event, label);
    }
}

/// What is wrong with a session that stopped without an error.
fn incomplete_success(outcome: Outcome, summary: &RecordingSummary) -> Option<Failure> {
    let RecordingSummary {
        saved_invalid,
        incomplete,
        publication_failures,
        ..
    } = summary;
    let reason = match outcome {
        Outcome::Ok => return None,
        Outcome::PublicationFailed => format!(
            "{publication_failures} not stored, {saved_invalid} invalid, {incomplete} incomplete"
        ),
        _ => format!("{saved_invalid} invalid, {incomplete} incomplete"),
    };
    Some(Failure::new(
        outcome,
        "Not every recording is valid",
        reason,
    ))
}

/// Whether a client gets the event. The session log has every event.
fn is_streamed(body: &EventBody, inputs_enabled: bool) -> bool {
    match body {
        EventBody::TriggerEligibility(_) => inputs_enabled,
        EventBody::Acknowledgement(event) => event.failure.is_some() && !event.repeated_failure,
        EventBody::FrameLoss(FrameLoss::SegmentSummary(event)) => {
            !event.valid && !event.repeated_failure
        }
        EventBody::SessionStart(_)
        | EventBody::Startup(_)
        | EventBody::AcknowledgementStartup(_)
        | EventBody::PreviewReady(_)
        | EventBody::PreviewFailure(_)
        | EventBody::Lifecycle(_)
        | EventBody::Request(_)
        | EventBody::WriterComplete(_)
        | EventBody::WriterFailure(_)
        | EventBody::SegmentIncompleteQueued(_)
        | EventBody::SegmentIncomplete(_)
        | EventBody::CapacityReleased(_)
        | EventBody::IntegrityFault(_)
        | EventBody::RecoveryStarted(_)
        | EventBody::RecoveryAcquisitionStopped(_)
        | EventBody::RecoveryRestarting(_)
        | EventBody::RecoveryRetry(_)
        | EventBody::RecoveryHistoryReady(_)
        | EventBody::RecoveryComplete(_)
        | EventBody::RecoveryCancelled(_)
        | EventBody::RecoveryFailed(_)
        | EventBody::TuningLocked(_)
        | EventBody::CleanupFailure(_)
        | EventBody::ShutdownRequested(_)
        | EventBody::ShutdownComplete(_) => true,
        EventBody::FrameLoss(FrameLoss::Observed(_))
        | EventBody::ResourcePreflight(_)
        | EventBody::HardwareConfiguration(_)
        | EventBody::FrontGpioStartup(_)
        | EventBody::BoundaryUnavailable(_)
        | EventBody::CaptureComplete(_)
        | EventBody::WriterStart(_)
        | EventBody::PublicationContinuity(_)
        | EventBody::PublicationDrained(_)
        | EventBody::PublicationMonitor(_)
        | EventBody::CameraTiming(_)
        | EventBody::IntegrityCounters(_)
        | EventBody::AcquisitionStopped(_)
        | EventBody::ConfigurationApplied(_)
        | EventBody::TuningUnlocked(_)
        | EventBody::TuningOverwrite(_)
        | EventBody::TuningReload(_)
        | EventBody::TuningRearmWaitingInput(_)
        | EventBody::TuningOperationFailed(_)
        | EventBody::TuningRoiContext(_)
        | EventBody::TuningRoiSuggestion(_)
        | EventBody::Failure(_) => false,
    }
}
