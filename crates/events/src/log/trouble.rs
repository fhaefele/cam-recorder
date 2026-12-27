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
    /// The operator may have to switch the board off.
    outputs: Option<Trouble>,
    /// A failed publication takes precedence over an interrupted recovery.
    publication: Option<Trouble>,
    /// The first other error with which the session says it ended.
    error: Option<Trouble>,
    /// Why the session stopped, if something could not be written or if nobody but
    /// itself ended its recovery.
    stop: Option<Trouble>,
    /// A fault from which the session has not recovered yet.
    pub fault: Option<Trouble>,
    /// The first trouble while the session was shut down.
    shutdown: Option<Trouble>,
    writer_error: Option<String>,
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
        let error = Trouble {
            outcome,
            reason: format!("the session ended with an error: {message}"),
        };
        if outcome == Outcome::PublicationFailed {
            self.publication = Some(error);
        } else {
            self.error.get_or_insert(error);
        }
    }

    /// The episode has no error type. A terminal failure can say what ended it.
    pub fn recovery_failed(&mut self, message: &str) {
        self.stop.get_or_insert_with(|| Trouble {
            outcome: Outcome::AcquisitionFailed,
            reason: format!("the session ended with an error: {message}"),
        });
    }

    /// Only a recording or the log that could not be written is trouble.
    pub fn stop_with(&mut self, reason: &StopReason) {
        let (slot, outcome, what) = match reason {
            StopReason::WriterFailure => (
                &mut self.publication,
                Outcome::PublicationFailed,
                "a recording",
            ),
            StopReason::LogFailure => (&mut self.stop, Outcome::RecordingFailed, "its log"),
            _ => return,
        };
        slot.get_or_insert_with(|| Trouble {
            outcome,
            reason: format!("the session stopped because {what} could not be written"),
        });
    }

    /// A writer can report its error before or after recovery fails.
    pub fn writer_failed(&mut self, message: &str) {
        self.writer_error.get_or_insert_with(|| message.to_owned());
    }

    /// The summary confirms that a recording could not be published. Keep the
    /// first writer error and the reason recovery ended, whichever came first.
    pub fn publication_failed(&mut self) {
        self.stop_with(&StopReason::WriterFailure);
        let Some(publication) = &mut self.publication else {
            return;
        };
        let reason = &mut publication.reason;
        if let Some(message) = &self.writer_error
            && !reason.contains(message)
        {
            reason.push_str(": ");
            reason.push_str(message);
        }
        let recovery = [&self.stop, &self.error]
            .into_iter()
            .flatten()
            .find(|other| other.outcome == Outcome::AcquisitionFailed);
        if let Some(other) = recovery
            && !reason.contains(&other.reason)
        {
            reason.push_str(". ");
            reason.push_str(&other.reason);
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

    pub fn outputs_unsafe(&mut self, reason: String) {
        self.outputs.get_or_insert(Trouble {
            outcome: Outcome::RecordingFailed,
            reason,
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
        let all = [
            &self.outputs,
            &self.publication,
            &self.error,
            &self.stop,
            &self.fault,
            &self.shutdown,
        ];
        all.into_iter().find_map(Option::as_ref)
    }
}
