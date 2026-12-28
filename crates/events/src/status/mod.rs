//! The view of a running recording on stdout and stderr.

mod panics;
mod render;
mod shorten;
mod stream;

pub use render::EventRenderer;
pub use stream::{StatusStream, StatusTarget};

use panics::PanicReports;
use stream::CLOSE_TIMEOUT;

use crate::{
    Event, EventBody, Failure, FrameLoss, Outcome, RecordingSummary, Role, Style,
    camera_output::{CameraLines, bounded_line, cut},
    json,
    log::{RecordingResult, Session, SessionEnd, UnknownEnd},
    queue::OnWritten,
    report,
};
use serde::Serialize;
use std::fmt::Write;

/// Much more than a reason needs. A longer one would not fit into the queue, and
/// the reader would get none.
const FAILURE_CHARS: usize = 10_000;

/// The session log in the run directory.
const LOG_NAME: &str = "runtime.jsonl";

/// How many recordings are named at the end that are not valid.
const NAMED_RECORDINGS: usize = 10;

/// Shows the events of `cam-recorder record`, either as text for people or as
/// JSON Lines for a client.
///
/// No method waits for the reader or reports a failure, because the recording
/// must not depend on its display. See [`StatusStream`]. Only the last ones,
/// [`finished`](Self::finished), [`failed`](Self::failed) and
/// [`close`](Self::close), wait for a quarter of a second.
///
/// The caller passes every event of the session log, in the same order. From
/// them this keeps its own account of the recordings, by the same rules as
/// [`SessionEnd`], so that a session cannot call itself a success if its events
/// say something else.
///
/// Whatever the outcome, stderr gets one account at the end: why the session
/// failed, which recordings are not valid, and that a part of stdout was lost.
/// If stderr did not take every message until the last event for a client, that
/// event says so. If both are lost, only the exit code and the session log are
/// left.
pub struct RecordStatus {
    /// First, so that it is dropped before the stream that it needs.
    panics: Option<PanicReports>,
    form: Form,
    output: StatusStream,
    notice_written: Option<OnWritten>,
    errors: StatusStream,
    error_style: Style,
    session: Session,
    /// How many events there were, which is the line of the last one in the log.
    events: u64,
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
    /// Only there if it is true. A panic or a failure can be missing on stderr.
    /// Lines of the camera library do not count.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    stderr_incomplete: bool,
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
/// for its reader and is not shortened. `is_told` says whether stderr took the
/// message.
pub fn usage_error_event(failure: &Failure, is_told: bool) -> String {
    let message = failure.to_string();
    let mut line = json::line(&FinalEvent {
        event: "error",
        event_version: Event::VERSION,
        outcome: failure.outcome,
        stderr_incomplete: !is_told,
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
            panics: None,
            notice_written: None,
            form,
            output,
            errors,
            error_style,
            session: Session::default(),
            events: 0,
        }
    }

    /// Run once on the output thread after the next notice reaches stdout in full.
    /// The callback must not block. Disabled, failed and shortened output never count.
    pub fn on_next_notice_written(&mut self, written: impl FnOnce() + Send + Sync + 'static) {
        self.notice_written = Some(Box::new(written));
    }

    pub fn event(&mut self, event: &Event) {
        let written = if matches!(event.body, EventBody::Notice(_)) {
            self.notice_written.take()
        } else {
            None
        };
        self.events += 1;
        self.session.observe_event(self.events, event);
        // A writer may keep the final failure waiting. The operator needs to
        // know about the outputs now, even when nobody reads stdout.
        if let EventBody::CleanupFailure(failure) = &event.body
            && failure.stage == crate::CleanupStage::HardwareClose
            && failure.error_type == crate::ErrorType::Hardware
        {
            self.warning(&failure.message);
        }
        match &mut self.form {
            Form::Text(renderer) => {
                if let Some(text) = renderer.render(event) {
                    self.output.send_text_with(text, written);
                }
            }
            Form::Json { inputs_enabled } => {
                if let EventBody::Startup(startup) = &event.body {
                    *inputs_enabled =
                        startup.keyboard_binding.is_some() || startup.front_gpio_enabled;
                }
                if is_streamed(&event.body, *inputs_enabled) {
                    self.output.send_json(&event.encoded(), "", written);
                }
            }
        }
    }

    /// Shows a warning on stderr, even after the session log has closed.
    pub fn warning(&self, message: &str) {
        self.errors.send_text(
            self.error_style
                .paint(Role::Warning, &bounded_line(message)),
        );
    }

    /// Counts from the events seen so far, for a session that lost its own summary.
    /// Recordings without a result also count as publication failures.
    pub fn counts_so_far(&self) -> (RecordingSummary, u64) {
        let missing = self
            .session
            .recordings()
            .iter()
            .filter(|(_, result)| result.is_none())
            .count();
        (self.session.counts(), missing as u64)
    }

    /// Reports a session that stopped without an error, and returns its outcome.
    ///
    /// The events have to prove that. It is a failure if they do not end with
    /// `shutdown-complete`, if they contradict each other or its totals, if they
    /// say themselves that the session went wrong, see
    /// [`LogReader::reported_trouble`](crate::LogReader::reported_trouble), or if
    /// they do not agree with these arguments:
    ///
    /// - `artifact_paths` are the valid and invalid recordings in the order of
    ///   their acceptance, with the same paths as in the events.
    /// - `run_directory` is that of `session-start`, or `None` if the directory
    ///   was removed because no request was accepted.
    pub fn finished(&mut self, run_directory: Option<&str>, artifact_paths: &[String]) -> Outcome {
        let summary = match self.proven_summary(run_directory, artifact_paths) {
            Ok(summary) => summary,
            Err((outcome, reason)) => {
                return self.failed(&Failure::new(outcome, "Recording failed", reason));
            }
        };
        let outcome = Outcome::of_session(&summary);
        if let Form::Text(renderer) = &self.form {
            let mut text = renderer.summary(&summary);
            if run_directory.is_none() {
                text.push_str("\nNo run directory retained.");
            }
            self.output.send_text(text);
        }
        self.name_imperfect_recordings();
        let details = FinalDetails::Finished {
            run_directory,
            artifact_paths,
            summary,
        };
        self.send_final("finished", outcome, details, "");
        outcome
    }

    /// The totals, or why the session did not simply stop.
    pub fn proven_summary(
        &self,
        run_directory: Option<&str>,
        artifact_paths: &[String],
    ) -> Result<RecordingSummary, (Outcome, String)> {
        if let Some(trouble) = self.session.reported_trouble() {
            return Err((trouble.outcome, trouble.reason.clone()));
        }
        self.agreed_summary(run_directory, artifact_paths)
            .map_err(|reason| (Outcome::RecordingFailed, reason))
    }

    /// The totals, if the events and the arguments of `finished` agree.
    fn agreed_summary(
        &self,
        run_directory: Option<&str>,
        artifact_paths: &[String],
    ) -> Result<RecordingSummary, String> {
        let summary = match self.session.end() {
            SessionEnd::Stopped(summary) => summary,
            SessionEnd::Unknown(reason) => {
                // The log is gone if no directory was kept.
                let log = run_directory.map(|directory| format!("{directory}/{LOG_NAME}"));
                let event = self.session.problem_event();
                let event = event.map(|name| format!("event {name}"));
                let places: Vec<_> = event.into_iter().chain(log).collect();
                let reason = match reason {
                    UnknownEnd::NoShutdown => "the session ended without its totals".into(),
                    reason => format!("the session contradicts itself: {reason}"),
                };
                return Err(match &*places {
                    [] => reason,
                    places => format!("{reason} ({})", places.join(", ")),
                });
            }
        };
        let is_known = match run_directory {
            None => summary.accepted() == 0,
            known => known == self.session.run_directory(),
        };
        if !is_known {
            return Err(match run_directory {
                Some(named) => format!(
                    "the session names {named} as its run directory, but its events have {}",
                    self.session.run_directory().unwrap_or("none")
                ),
                None => "the session names no run directory for its recordings".into(),
            });
        }
        let recordings = self.session.recordings().into_iter();
        let mut saved = recordings
            .filter(|(_, result)| {
                matches!(
                    result,
                    Some(
                        RecordingResult::Valid
                            | RecordingResult::Unproven
                            | RecordingResult::Invalid
                    )
                )
            })
            .map(|(path, _)| path);
        let mut named = artifact_paths.iter().map(String::as_str);
        loop {
            match (named.next(), saved.next()) {
                (None, None) => return Ok(summary),
                (named, saved) if named == saved => {}
                (named, saved) => {
                    return Err(format!(
                        "the session names the recording {} where its events have {}",
                        named.unwrap_or("none"),
                        saved.unwrap_or("none")
                    ));
                }
            }
        }
    }

    /// Reports a session that ended with an error, and returns its outcome. A
    /// label or reason of more than 10000 characters is cut.
    ///
    /// The totals are those that follow from the events. A session that has
    /// accepted a request was not interrupted before it could do its work.
    pub fn failed(&mut self, failure: &Failure) -> Outcome {
        let summary = Some(self.session.counts())
            .filter(|summary| summary.accepted() > 0 || summary.rejected > 0);
        let late = (failure.outcome == Outcome::Interrupted
            && summary.is_some_and(|summary| summary.accepted() > 0))
        .then(|| {
            Failure::new(
                Outcome::RecordingFailed,
                "Recording failed",
                "the session was interrupted after it had accepted a request",
            )
        });
        let failure = late.as_ref().unwrap_or(failure);
        let failure = &Failure {
            outcome: failure.outcome,
            label: cut(&failure.label, FAILURE_CHARS).into_owned(),
            reason: failure
                .reason
                .as_ref()
                .map(|reason| cut(reason, FAILURE_CHARS).into_owned()),
            diagnostic: failure.diagnostic.clone(),
        };
        if let (Form::Text(renderer), Some(summary)) = (&self.form, &summary) {
            self.output.send_text(renderer.summary(summary));
        }
        self.errors
            .send_text(report::failure_line(failure, self.error_style));
        self.name_imperfect_recordings();
        let details = FinalDetails::Error {
            message: failure.to_string(),
            diagnostic: failure.diagnostic.as_ref(),
            summary,
            error: None,
        };
        self.send_final("error", failure.outcome, details, &failure.label);
        failure.outcome
    }

    /// Says on stderr which recordings are not valid, because the reader of
    /// stdout may be gone.
    fn name_imperfect_recordings(&self) {
        let recordings = self.session.recordings().into_iter();
        let imperfect: Vec<_> = recordings
            .filter_map(|(path, result)| {
                let problem = match result {
                    Some(RecordingResult::Valid) => return None,
                    Some(RecordingResult::Unproven) => "not proven valid",
                    Some(RecordingResult::Invalid) => "invalid",
                    Some(RecordingResult::Incomplete) => "incomplete",
                    Some(RecordingResult::Failed) => "publication failed",
                    None => "without a known result",
                };
                Some((path, problem))
            })
            .collect();
        if imperfect.is_empty() {
            return;
        }
        let all = self.session.counts().accepted();
        let directory = self.session.run_directory();
        let place = directory.map_or_else(String::new, |directory| format!(" in {directory}"));
        let head = Failure::new(
            Outcome::CaptureInvalid,
            "Not every recording is valid",
            cut(
                &format!("{} of {all}{place}", imperfect.len()),
                FAILURE_CHARS,
            ),
        );
        let mut text = report::failure_line(&head, self.error_style);
        for (path, problem) in imperfect.iter().take(NAMED_RECORDINGS) {
            let name = path.rsplit_once('/').map_or(*path, |(_, name)| name);
            let _ = write!(text, "\n  {}: {problem}", bounded_line(name));
        }
        if let Some(more @ 1..) = imperfect.len().checked_sub(NAMED_RECORDINGS) {
            let _ = write!(text, "\n  and {more} more");
        }
        self.errors.send_text(text);
    }

    /// Whether the operator requested diagnostics from the entire capture.
    pub fn is_verbose(&self) -> bool {
        matches!(&self.form, Form::Text(renderer) if renderer.verbose)
    }

    /// Shows on stderr what the camera program printed. The camera library
    /// writes there whatever it likes, so this never reaches stdout. It is not
    /// in the session log either, whose readers know every kind of line.
    ///
    /// If stderr is not read in time, these lines are left out first.
    pub fn camera_output(&mut self, text: &str, failed: bool) {
        let CameraLines { omitted, shown } = CameraLines::of(text, self.is_verbose(), failed);
        if omitted > 0 {
            self.errors.leave_out(omitted);
        }
        for line in shown {
            self.errors.send_extra(line);
        }
    }

    /// Reports the panics of all threads as lines on stderr, until
    /// [`close`](Self::close).
    ///
    /// Rust would write them directly. If nobody reads stderr, the failed thread
    /// then waits forever, and so does everything that waits for that thread.
    ///
    /// The failed thread waits at most 0.25 seconds until its line is written,
    /// because a panic can also end the process, for example in a function that
    /// C calls. After one wait in vain, no later panic waits.
    ///
    /// Such a panic, and one while another unwinds, has a limit that no hook can
    /// change: Rust itself writes a last line to stderr before it ends the
    /// process. If nobody reads stderr, the process hangs there until somebody
    /// does, or until `SIGQUIT` or `SIGKILL` ends it.
    ///
    /// After ten panics, only their number is told, at the end of the session.
    ///
    /// The line has the place and the message. There is no backtrace, whatever
    /// `RUST_BACKTRACE` says.
    pub fn report_panics(&mut self) {
        if self.panics.is_none() {
            self.panics = Some(PanicReports::start(self.errors.share()));
        }
    }

    /// Gives the readers at most 0.25 seconds each to take the rest. If a part of
    /// stdout was lost, stderr says so.
    ///
    /// Rust writes later panics itself again, so that none of them ends up in a
    /// stream that is closed.
    pub fn close(mut self) {
        // From here on, Rust reports panics itself. Those before are told now.
        self.panics = None;
        if let Some(loss) = self.output.close() {
            let loss = bounded_line(&format!("The output is not complete, {loss}"));
            self.errors
                .send_text(self.error_style.paint(Role::Warning, &loss));
        }
        self.errors.close();
    }

    /// The last line for a client. It comes after everything on stderr, so that it
    /// can say whether that has arrived. A person has no such line.
    fn send_final(
        &self,
        event: &'static str,
        outcome: Outcome,
        details: FinalDetails,
        label: &str,
    ) {
        if matches!(self.form, Form::Text(_)) {
            return;
        }
        if let Some(panics) = &self.panics {
            panics.tell_rest();
        }
        let event = FinalEvent {
            event,
            event_version: Event::VERSION,
            outcome,
            stderr_incomplete: !self.errors.wait(CLOSE_TIMEOUT),
            details,
        };
        self.output.send_json(&event, label, None);
    }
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
        | EventBody::Notice(_)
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
        | EventBody::TuningRestarting(_)
        | EventBody::TuningOverwrite(_)
        | EventBody::TuningReload(_)
        | EventBody::TuningRearmWaitingInput(_)
        | EventBody::TuningOperationFailed(_)
        | EventBody::TuningRoiContext(_)
        | EventBody::TuningRoiSuggestion(_)
        | EventBody::Failure(_) => false,
    }
}
