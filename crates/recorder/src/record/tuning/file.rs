//! File results are announced with the revision current at delivery. An
//! overdue Save may still have written an earlier revision to the session TOML.

use cam_recorder_events::{Diagnostic, EventBody, NoFacts, Notice, TuningOperationFailed};
use cam_recorder_tuning::FileProblem;
use cam_recorder_tuning_web::{FileEvent, FileOutcome};

pub(super) fn events(file: FileEvent, current: u32) -> Vec<EventBody> {
    let FileEvent {
        operation,
        action,
        revision,
        late,
        outcome,
    } = file;
    let context = || {
        let when = if late {
            "Late result for"
        } else {
            "Result for"
        };
        let mut text = format!("{when} {action} {operation} submitted at revision {revision}");
        if current != revision {
            text.push_str(&format!(" (active revision {current})"));
        }
        text
    };
    let notice = |text: &str| {
        EventBody::Notice(Notice {
            message: format!("{}. {text}", context()),
        })
    };
    let failed = |state: &str, message: String| {
        let diagnostic = Diagnostic::new()
            .with("submitted_revision", u64::from(revision))
            .with("file_state", state);
        EventBody::TuningOperationFailed(TuningOperationFailed {
            operation: operation.clone(),
            action: action.into(),
            message: if late || current != revision {
                format!("{}. {message}", context())
            } else {
                message
            },
            diagnostic: Some(diagnostic),
        })
    };

    let mut result = Vec::new();
    let replaced = matches!(outcome, FileOutcome::Overwritten { .. });
    match outcome {
        FileOutcome::Overwritten { not_synced } | FileOutcome::Unchanged { not_synced } => {
            // The marker has no fields. Its revision would describe the wrong
            // settings if another Apply finished before the worker answered.
            if replaced && current == revision {
                result.push(EventBody::TuningOverwrite(NoFacts {}));
            }
            if late || current != revision || not_synced.is_some() {
                let mut message = if replaced {
                    format!("The session file was replaced with revision {revision}.")
                } else {
                    format!("The session file already matched revision {revision}.")
                };
                if let Some(reason) = not_synced {
                    message.push_str(&format!(" Disk sync was not confirmed. {reason}"));
                }
                result.push(notice(&message));
            }
        }
        FileOutcome::ConfirmedAfterLoss(reason) => {
            result.push(notice(&format!(
                "The session file was read back and matched revision {revision}. Replacement and disk sync are unconfirmed. {reason}"
            )));
        }
        FileOutcome::Reloaded => result.push(EventBody::TuningReload(NoFacts {})),
        FileOutcome::BaselineUpdated => {
            result.push(notice(
                "Updated the saved settings and left the draft unchanged.",
            ));
        }
        FileOutcome::NotStaged(reason) => result.push(failed(
            "read",
            format!("The saved settings were updated but could not replace the draft. {reason}"),
        )),
        FileOutcome::Failed(FileProblem::AsKnown(reason)) => result.push(failed(
            "unchanged",
            format!("The session file is unchanged. {reason}"),
        )),
        FileOutcome::Failed(FileProblem::Unknown(reason)) => result.push(failed(
            "unknown",
            format!("The contents of the session file are unknown. {reason}"),
        )),
        FileOutcome::Overdue(reason) => result.push(failed(
            "pending",
            format!("The file operation is still pending. {reason}"),
        )),
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use cam_recorder_events::{Event, HostNanos, LogReader};
    use std::num::NonZeroU64;

    fn logged(
        action: &'static str,
        outcome: FileOutcome,
        late: bool,
        current: u32,
    ) -> Vec<EventBody> {
        let file = FileEvent {
            operation: "op-5".into(),
            action,
            revision: 3,
            late,
            outcome,
        };
        let bodies = events(file, current);
        for body in &bodies {
            let event = Event {
                monotonic_ns: HostNanos(100),
                acquisition_index: NonZeroU64::MIN,
                configuration_revision: current.into(),
                body: body.clone(),
            };
            let line = event.to_json() + "\n";
            let entry = LogReader::new(line.as_bytes()).next().unwrap();
            assert_eq!(entry.content.unwrap().into_event(), Some(event));
        }
        bodies
    }

    #[test]
    fn only_a_replacement_gets_the_corresponding_file_marker() {
        let overwritten = FileOutcome::Overwritten { not_synced: None };
        assert_eq!(
            logged("save", overwritten, false, 3),
            [EventBody::TuningOverwrite(NoFacts {})]
        );
        let unchanged = FileOutcome::Unchanged { not_synced: None };
        assert!(logged("save", unchanged, false, 3).is_empty());
        assert_eq!(
            logged("reload", FileOutcome::Reloaded, false, 3),
            [EventBody::TuningReload(NoFacts {})]
        );
        let late = logged("reload", FileOutcome::BaselineUpdated, true, 4);
        assert!(
            matches!(&late[..], [EventBody::Notice(note)] if note.message.contains("draft unchanged"))
        );
    }

    #[test]
    fn a_late_save_reports_what_reached_disk_even_after_another_apply() {
        let written = FileOutcome::Overwritten {
            not_synced: Some("sync error".into()),
        };
        let same = logged("save", written.clone(), true, 3);
        assert!(
            matches!(&same[..], [EventBody::TuningOverwrite(_), EventBody::Notice(note)]
            if note.message.contains("sync error"))
        );
        let later = logged("save", written, true, 7);
        let [EventBody::Notice(note)] = &later[..] else {
            panic!("{later:?}")
        };
        for fact in [
            "Late",
            "op-5",
            "replaced with revision 3",
            "active revision 7",
            "sync error",
        ] {
            assert!(note.message.contains(fact), "{note:?}");
        }
    }

    #[test]
    fn readback_does_not_prove_a_replacement_or_sync() {
        for outcome in [
            FileOutcome::ConfirmedAfterLoss("no answer".into()),
            FileOutcome::Unchanged {
                not_synced: Some("no answer".into()),
            },
        ] {
            let logged = logged("save", outcome, false, 3);
            assert!(matches!(&logged[..], [EventBody::Notice(note)]
                if note.message.contains("no answer") && note.message.contains("revision 3")));
        }
    }

    #[test]
    fn a_timeout_and_the_final_failure_identify_the_same_operation() {
        for (action, outcome, late, state) in [
            (
                "save",
                FileOutcome::Overdue("waiting".into()),
                false,
                "pending",
            ),
            (
                "save",
                FileOutcome::Failed(FileProblem::Unknown("no answer".into())),
                true,
                "unknown",
            ),
            (
                "save",
                FileOutcome::Failed(FileProblem::AsKnown("denied".into())),
                false,
                "unchanged",
            ),
            (
                "reload",
                FileOutcome::NotStaged("invalid draft".into()),
                false,
                "read",
            ),
        ] {
            let logged = logged(action, outcome, late, if late { 7 } else { 3 });
            let [EventBody::TuningOperationFailed(problem)] = &logged[..] else {
                panic!("{logged:?}")
            };
            assert_eq!(problem.operation, "op-5");
            assert_eq!(problem.action, action);
            assert_eq!(problem.message.contains("Late"), late);
            let fields = problem.diagnostic.as_ref().unwrap().fields();
            assert_eq!(fields["submitted_revision"], 3);
            assert_eq!(fields["file_state"], state);
        }
    }
}
