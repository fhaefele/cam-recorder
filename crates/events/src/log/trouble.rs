use crate::{ErrorType, Outcome, StopReason};

/// Why a session is no success, as a sentence, and the outcome that it has.
pub(crate) struct Trouble {
    pub outcome: Outcome,
    pub reason: String,
}

/// What a session says itself against its success. Its log can be whole and
/// consistent all the same.
#[derive(Default)]
pub(super) struct Troubles {
    /// The first error with which the session says it ended.
    error: Option<Trouble>,
    /// Why the session stopped, if something could not be written or if nobody but
    /// itself ended its recovery.
    stop: Option<Trouble>,
    /// A fault from which the session has not recovered yet.
    pub fault: Option<Trouble>,
    /// The first trouble while the session was shut down.
    shutdown: Option<Trouble>,
    has_writer_error: bool,
}

impl Troubles {
    pub fn end_with(&mut self, error: &ErrorType, message: &str) {
        // The exact outcome of an error that ends a session after its start.
        let outcome = match error {
            ErrorType::Acquisition => Outcome::AcquisitionFailed,
            ErrorType::Publication => Outcome::PublicationFailed,
            ErrorType::Resources => Outcome::ResourcesUnavailable,
            _ => Outcome::RecordingFailed,
        };
        self.error.get_or_insert_with(|| Trouble {
            outcome,
            reason: format!("the session ended with an error: {message}"),
        });
    }

    /// Only a recording or the log that could not be written is trouble.
    pub fn stop_with(&mut self, reason: &StopReason) {
        let (outcome, what) = match reason {
            StopReason::WriterFailure => (Outcome::PublicationFailed, "a recording"),
            StopReason::LogFailure => (Outcome::RecordingFailed, "its log"),
            _ => return,
        };
        self.stop.get_or_insert_with(|| Trouble {
            outcome,
            reason: format!("the session stopped because {what} could not be written"),
        });
    }

    /// A writer can still be finishing a recording when recovery fails.
    /// Keep its first error alongside the reason for stopping.
    pub fn writer_failed(&mut self, message: &str) {
        if !self.has_writer_error
            && let Some(trouble) = self.error.as_mut().or(self.stop.as_mut())
            && trouble.outcome == Outcome::AcquisitionFailed
        {
            trouble
                .reason
                .push_str(". A recording could not be written: ");
            trouble.reason.push_str(message);
            self.has_writer_error = true;
        }
    }

    /// No later recovery makes up for one that the session gave up.
    pub fn give_up_with(&mut self, fault: &str) {
        self.stop.get_or_insert_with(|| Trouble {
            outcome: Outcome::AcquisitionFailed,
            reason: format!("the session gave up its recovery from a fault: {fault}"),
        });
    }

    pub fn fail_with(&mut self, reason: &str) {
        self.fault.get_or_insert_with(|| Trouble {
            outcome: Outcome::AcquisitionFailed,
            reason: format!("the session did not recover from a fault: {reason}"),
        });
    }

    pub fn shut_down_with(&mut self, reason: String) {
        self.shutdown.get_or_insert(Trouble {
            outcome: Outcome::RecordingFailed,
            reason,
        });
    }

    /// What explains the most. A session that stopped because of a disk had no
    /// time to recover its cameras.
    pub fn first(&self) -> Option<&Trouble> {
        let all = [&self.error, &self.stop, &self.fault, &self.shutdown];
        all.into_iter().find_map(Option::as_ref)
    }
}
