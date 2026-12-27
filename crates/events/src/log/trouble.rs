use crate::{
    AcknowledgementOutput, CleanupFailure, CleanupStage, EventBody, ShutdownComplete, StopReason,
    Stopped,
};

/// What a session says itself against its success. Its log can be whole and
/// consistent all the same.
#[derive(Default)]
pub(super) struct Troubles {
    /// The first error with which the session says it ended.
    error: Option<String>,
    /// The first of all other troubles that stay.
    lasting: Option<String>,
    /// A fault from which the session has not recovered yet.
    fault: Option<String>,
    recovery_cancelled: bool,
}

impl Troubles {
    pub fn observe(&mut self, body: &EventBody) {
        let lasting = match body {
            EventBody::Failure(failure) => return self.end_with(&failure.message),
            EventBody::RecoveryFailed(failure) => return self.end_with(&failure.message),
            EventBody::IntegrityFault(fault) => return self.fail_with(&fault.fault.reason),
            EventBody::RecoveryStarted(recovery) => return self.fail_with(&recovery.fault.reason),
            // Repeats the faults, or tells one that has no event of its own.
            EventBody::AcquisitionStopped(stopped) => {
                if let Some(fault) = stopped.integrity_faults.first() {
                    self.fail_with(&fault.reason);
                } else if stopped.observation_losses > 0 {
                    self.fail_with("frames were lost");
                }
                return;
            }
            EventBody::RecoveryComplete(_) => {
                self.fault = None;
                return;
            }
            EventBody::RecoveryCancelled(cancelled) => {
                // The operator does not wait for the cameras any more.
                self.fault = None;
                self.recovery_cancelled = true;
                stopped_by(&cancelled.reason)
            }
            EventBody::ShutdownRequested(stop) if stop.reason == StopReason::IntegrityFault => {
                return self.fail_with("the reason to stop was a fault");
            }
            EventBody::ShutdownRequested(stop) => stopped_by(&stop.reason),
            EventBody::CleanupFailure(failure) => not_cleaned_up(failure),
            EventBody::ShutdownComplete(shutdown) => not_shut_down(shutdown),
            _ => None,
        };
        self.lasting = self.lasting.take().or(lasting);
    }

    fn end_with(&mut self, message: &str) {
        self.error
            .get_or_insert_with(|| format!("the session ended with an error: {message}"));
    }

    fn fail_with(&mut self, reason: &str) {
        if !self.recovery_cancelled {
            self.fault.get_or_insert_with(|| {
                format!("the session did not recover from a fault: {reason}")
            });
        }
    }

    /// What explains the most, as a sentence.
    pub fn first(&self) -> Option<&str> {
        let all = [&self.error, &self.fault, &self.lasting];
        all.into_iter().find_map(Option::as_deref)
    }
}

fn stopped_by(reason: &StopReason) -> Option<String> {
    let what = match reason {
        StopReason::WriterFailure => "a recording",
        StopReason::LogFailure => "its log",
        _ => return None,
    };
    Some(format!(
        "the session stopped because {what} could not be written"
    ))
}

/// A terminal that stays as it was is no harm to the recordings.
fn not_cleaned_up(failure: &CleanupFailure) -> Option<String> {
    let CleanupFailure { stage, message, .. } = failure;
    (*stage != CleanupStage::TerminalRestore)
        .then(|| format!("the session failed to clean up ({stage}): {message}"))
}

/// Only a session that never opened its cameras may leave their state unknown.
fn not_shut_down(shutdown: &ShutdownComplete) -> Option<String> {
    let ShutdownComplete { summary, stopped } = shutdown;
    let Stopped {
        acknowledgement_output: output,
        frame_triggers_stopped,
        outstanding_segments: outstanding,
    } = stopped;
    let is_unused = *output == AcknowledgementOutput::NotOpened && summary.accepted() == 0;
    match frame_triggers_stopped {
        Some(true) => {}
        Some(false) => return Some("the session ended without stopping the Frame Triggers".into()),
        None if is_unused => {}
        None => return Some("the session does not know whether the Frame Triggers stopped".into()),
    }
    if *output != AcknowledgementOutput::Low && !is_unused {
        return Some(format!(
            "the session left the acknowledgement output in the state {output}"
        ));
    }
    (*outstanding > 0).then(|| format!("the session ended with {outstanding} outstanding segments"))
}
