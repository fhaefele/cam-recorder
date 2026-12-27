use crate::{
    AcknowledgementOutput, CleanupFailure, CleanupStage, DrainReason, ErrorType, EventBody,
    FrameLoss, Outcome, ShutdownComplete, StopReason, Stopped,
};

/// Why a session is no success, as a sentence, and the outcome that it has.
pub(crate) struct Trouble {
    pub outcome: Outcome,
    pub reason: String,
}

impl Trouble {
    fn new(outcome: Outcome, reason: String) -> Self {
        Self { outcome, reason }
    }

    fn failed(reason: String) -> Self {
        Self::new(Outcome::RecordingFailed, reason)
    }
}

/// What a session says itself against its success. Its log can be whole and
/// consistent all the same.
#[derive(Default)]
pub(super) struct Troubles {
    /// The first error with which the session says it ended.
    error: Option<Trouble>,
    /// Why the session stopped, if something could not be written.
    stop: Option<Trouble>,
    /// A fault from which the session has not recovered yet.
    fault: Option<Trouble>,
    /// The first trouble while the session was shut down.
    shutdown: Option<Trouble>,
    /// The operator did not wait for a recovery.
    recovery_cancelled: bool,
}

impl Troubles {
    pub fn observe(&mut self, body: &EventBody) {
        let shutdown = match body {
            EventBody::Failure(failure) => {
                return self.end_with(outcome_of(&failure.error_type), &failure.message);
            }
            EventBody::RecoveryFailed(failure) => {
                return self.end_with(Outcome::AcquisitionFailed, &failure.message);
            }
            EventBody::IntegrityFault(fault) => return self.fail_with(&fault.fault.reason),
            // It can belong to no recording, or to a rejected request.
            EventBody::FrameLoss(FrameLoss::Observed(_)) => {
                return self.fail_with("a frame was lost");
            }
            EventBody::RecoveryStarted(recovery) => {
                self.recovery_cancelled = false;
                return self.fail_with(&recovery.fault.reason);
            }
            EventBody::RecoveryRetry(retry) => return self.fail_with(&retry.episode.fault.reason),
            EventBody::RecoveryAcquisitionStopped(_)
            | EventBody::RecoveryRestarting(_)
            | EventBody::RecoveryHistoryReady(_) => {
                return self.fail_with("its recovery has no end");
            }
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
                if is_from_operator(&cancelled.reason) {
                    self.fault = None;
                    self.recovery_cancelled = true;
                }
                return self.stop_with(&cancelled.reason);
            }
            EventBody::ShutdownRequested(stop) if stop.reason == StopReason::IntegrityFault => {
                return self.fail_with("the reason to stop was a fault");
            }
            EventBody::ShutdownRequested(stop) => return self.stop_with(&stop.reason),
            EventBody::PublicationDrained(drained)
                if drained.reason == DrainReason::WriterFailure =>
            {
                return self.stop_with(&StopReason::WriterFailure);
            }
            EventBody::CleanupFailure(failure) => not_cleaned_up(failure),
            EventBody::ShutdownComplete(shutdown) => not_shut_down(shutdown).map(Trouble::failed),
            _ => None,
        };
        self.shutdown = self.shutdown.take().or(shutdown);
    }

    fn stop_with(&mut self, reason: &StopReason) {
        self.stop = self.stop.take().or_else(|| stopped_by(reason));
    }

    fn end_with(&mut self, outcome: Outcome, message: &str) {
        self.error.get_or_insert_with(|| {
            Trouble::new(
                outcome,
                format!("the session ended with an error: {message}"),
            )
        });
    }

    fn fail_with(&mut self, reason: &str) {
        if !self.recovery_cancelled {
            self.fault.get_or_insert_with(|| {
                Trouble::new(
                    Outcome::AcquisitionFailed,
                    format!("the session did not recover from a fault: {reason}"),
                )
            });
        }
    }

    /// What explains the most. A session that stopped because of a disk had no
    /// time to recover its cameras.
    pub fn first(&self) -> Option<&Trouble> {
        let all = [&self.error, &self.stop, &self.fault, &self.shutdown];
        all.into_iter().find_map(Option::as_ref)
    }
}

/// The exact outcome of an error that ends a session after its start.
fn outcome_of(error: &ErrorType) -> Outcome {
    match error {
        ErrorType::Acquisition => Outcome::AcquisitionFailed,
        ErrorType::Publication => Outcome::PublicationFailed,
        ErrorType::Resources => Outcome::ResourcesUnavailable,
        _ => Outcome::RecordingFailed,
    }
}

/// Not if this version does not know the reason.
fn is_from_operator(reason: &StopReason) -> bool {
    matches!(
        reason,
        StopReason::CtrlC | StopReason::Sigterm | StopReason::Sighup | StopReason::TerminalClosed
    )
}

fn stopped_by(reason: &StopReason) -> Option<Trouble> {
    let (outcome, what) = match reason {
        StopReason::WriterFailure => (Outcome::PublicationFailed, "a recording"),
        StopReason::LogFailure => (Outcome::RecordingFailed, "its log"),
        _ => return None,
    };
    Some(Trouble::new(
        outcome,
        format!("the session stopped because {what} could not be written"),
    ))
}

/// A terminal that stays as it was is no harm to the recordings.
fn not_cleaned_up(failure: &CleanupFailure) -> Option<Trouble> {
    let CleanupFailure { stage, message, .. } = failure;
    (*stage != CleanupStage::TerminalRestore).then(|| {
        Trouble::failed(format!(
            "the session failed to clean up ({stage}): {message}"
        ))
    })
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
