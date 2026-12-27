//! One worker keeps the operator's original file, including its comments and link checks.

use std::{
    io,
    panic::catch_unwind,
    sync::mpsc::{self, Receiver, SyncSender},
    thread,
    time::{Duration, Instant, SystemTime},
};

use cam_recorder_config::{AppliedSession, LoadedSession, RequestedSession};
use cam_recorder_session_file::{SaveProblem, SessionFile};
use cam_recorder_tuning::{FileContent, FileProblem, LastingActionId, Request, Tuning};

/// The browser command and applied revision at submission. An overdue save
/// can finish after a different revision has taken effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEvent {
    pub operation: String,
    pub action: &'static str,
    pub revision: u32,
    pub late: bool,
    pub outcome: FileOutcome,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileOutcome {
    /// The file was replaced. Only this warrants tuning-overwrite.
    Overwritten {
        not_synced: Option<String>,
    },
    /// The file already had the applied settings.
    Unchanged {
        not_synced: Option<String>,
    },
    /// A read confirmed the settings after this error. Neither replacement
    /// by this recorder nor durability is certain.
    ConfirmedAfterLoss(String),
    /// The file replaced the draft. Only this warrants tuning-reload.
    Reloaded,
    /// A late reload updates the saved baseline and leaves the draft alone.
    BaselineUpdated,
    /// Tuning adopted the saved baseline but could not stage the settings.
    NotStaged(String),
    Failed(FileProblem),
    /// The operation is still pending. Its result will follow separately.
    Overdue(String),
}

impl FileOutcome {
    fn not_synced(&self) -> Option<String> {
        match self {
            Self::Overwritten { not_synced } | Self::Unchanged { not_synced } => not_synced.clone(),
            Self::ConfirmedAfterLoss(reason) => Some(reason.clone()),
            _ => None,
        }
    }
}

type Updated<T> = Result<(T, FileOutcome), FileProblem>;

struct Pending {
    id: LastingActionId,
    operation: String,
    action: &'static str,
    revision: u32,
    start: Option<Instant>,
}

impl Pending {
    fn event(&self, outcome: FileOutcome) -> FileEvent {
        FileEvent {
            operation: self.operation.clone(),
            action: self.action,
            revision: self.revision,
            late: self.start.is_none(),
            outcome,
        }
    }
}

pub(super) enum Work {
    Save(Box<AppliedSession>),
    Reload,
}

pub(crate) struct Files {
    orders: SyncSender<Work>,
    results: Receiver<Updated<RequestedSession>>,
    pending: Option<Pending>,
}

impl Files {
    pub(super) fn channels() -> (Self, Receiver<Work>, SyncSender<Updated<RequestedSession>>) {
        let (orders, work) = mpsc::sync_channel(1);
        let (done, results) = mpsc::sync_channel(1);
        let files = Self {
            orders,
            results,
            pending: None,
        };
        (files, work, done)
    }

    pub fn start(loaded: LoadedSession) -> io::Result<Self> {
        let mut file = SessionFile::from(loaded);
        let (files, work, done) = Self::channels();
        thread::Builder::new()
            .name("tuning files".into())
            .spawn(move || {
                for order in work {
                    let result = match order {
                        Work::Reload => file
                            .reload()
                            .map(|next| (next, FileOutcome::Reloaded))
                            .map_err(|e| {
                                // A diagnostic can quote part of a multi-megabyte file.
                                let mut reason = e.to_string();
                                reason.truncate(reason.floor_char_boundary(4096));
                                FileProblem::Unknown(reason)
                            }),
                        Work::Save(applied) => save(&file, &applied),
                    };
                    let result = result.map(|(next, outcome)| {
                        file = next;
                        (file.session().clone(), outcome)
                    });
                    if done.send(result).is_err() {
                        break;
                    }
                }
            })?;
        Ok(files)
    }

    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn submit(
        &mut self,
        id: LastingActionId,
        work: Work,
        operation: String,
        revision: u32,
        now: Instant,
    ) {
        // Tuning allows only one outstanding file action.
        let action = match work {
            Work::Save(_) => Request::Save.name(),
            Work::Reload => Request::Reload.name(),
        };
        self.pending = Some(Pending {
            id,
            operation,
            action,
            revision,
            start: Some(now),
        });
        let _ = self.orders.try_send(work);
    }

    pub fn service(&mut self, tuning: &mut Tuning, now: Instant) -> Option<FileEvent> {
        let pending = self.pending.as_mut()?;
        let result = match self.results.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(FileProblem::Unknown("the file worker stopped".into()))
            }
            Err(mpsc::TryRecvError::Empty) => {
                if now.saturating_duration_since(pending.start?) < Duration::from_secs(5) {
                    return None;
                }
                let reason = "no answer from the session file after five seconds".to_owned();
                tuning.file_overdue(pending.id, reason.clone());
                let event = pending.event(FileOutcome::Overdue(reason));
                pending.start = None;
                return Some(event);
            }
        };
        let outcome = match result {
            Ok((settings, outcome)) => {
                let not_synced = outcome.not_synced();
                tuning.file_done(
                    pending.id,
                    Ok(FileContent {
                        settings,
                        not_synced,
                    }),
                );
                if pending.start.is_none() && outcome == FileOutcome::Reloaded {
                    FileOutcome::BaselineUpdated
                } else {
                    outcome
                }
            }
            Err(error) => {
                tuning.file_done(pending.id, Err(error.clone()));
                FileOutcome::Failed(error)
            }
        };
        let event = pending.event(outcome);
        self.pending = None;
        Some(event)
    }
}

fn save(file: &SessionFile, applied: &AppliedSession) -> Updated<SessionFile> {
    let message = match catch_unwind(|| file.save(applied, SystemTime::now())) {
        Ok(Ok(saved)) => {
            let not_synced = saved.not_synced.map(|e| e.to_string());
            let outcome = if file.has(applied) {
                FileOutcome::Unchanged { not_synced }
            } else {
                FileOutcome::Overwritten { not_synced }
            };
            return Ok((saved.file, outcome));
        }
        Ok(Err(e)) if e.problem.is_file_as_known() => {
            return Err(FileProblem::AsKnown(e.to_string()));
        }
        Ok(Err(e)) if matches!(e.problem, SaveProblem::Uncertain(_)) => e.to_string(),
        Ok(Err(e)) => return Err(FileProblem::Unknown(e.to_string())),
        Err(_) => "the save ended without an answer".into(),
    };
    after_lost_answer(file, applied, message)
}

fn after_lost_answer(
    file: &SessionFile,
    applied: &AppliedSession,
    message: String,
) -> Updated<SessionFile> {
    if let Some(next) = file.confirm_save(applied) {
        return Ok((next, FileOutcome::ConfirmedAfterLoss(message)));
    }
    Err(FileProblem::Unknown(message))
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use super::*;
    use crate::tests::support;
    use cam_recorder_tuning::RefusalReason;

    #[test]
    fn a_late_reload_does_not_replace_a_new_edit() {
        let (mut files, work, done) = Files::channels();
        let mut rig = support::Rig::unlocked();
        let reload = rig.begin_lasting(Request::Reload);
        let start = Instant::now();
        files.submit(reload.id, Work::Reload, "read".into(), 0, start);
        assert!(matches!(work.try_recv(), Ok(Work::Reload)));
        let later = start + Duration::from_secs(5);
        let timeout = files.service(&mut rig.tuning, later).unwrap();
        assert!(matches!(timeout.outcome, FileOutcome::Overdue(_)));
        assert!(!timeout.late);
        assert!(files.service(&mut rig.tuning, later).is_none());
        assert_eq!(rig.refused(Request::Save), RefusalReason::Busy);
        rig.stage(|draft| draft.frame_rate_hz = 80.0);
        done.send(Ok((support::session(), FileOutcome::Reloaded)))
            .unwrap();
        assert_eq!(
            files.service(&mut rig.tuning, later),
            Some(FileEvent {
                operation: "read".into(),
                action: "reload",
                revision: 0,
                late: true,
                outcome: FileOutcome::BaselineUpdated,
            })
        );
        assert!(files.pending.is_none());
        assert_eq!(rig.tuning.status().draft.frame_rate_hz, 80.0);
    }

    #[test]
    fn a_lost_answer_can_confirm_a_rounded_pulse_but_not_an_external_edit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.toml");
        let link = directory.path().join("recordings");
        symlink("first", &link).unwrap();
        fs::write(
            &path,
            support::SESSION.replace("/srv/recordings", "recordings"),
        )
        .unwrap();
        let file = SessionFile::read(&path).unwrap();
        let mut trial = support::trial(file.session());
        trial.trigger.as_mut().unwrap().pulse_width_us = 12.0016;
        let applied =
            cam_recorder_tuning::judge(file.session(), &trial, &support::limits()).unwrap();
        let check = || after_lost_answer(&file, &applied, "lost".into());
        assert!(check().is_err());
        let saved = file.save(&applied, SystemTime::now()).unwrap();
        fs::remove_file(&link).unwrap();
        symlink("second", &link).unwrap();
        assert!(!SessionFile::read(&path).unwrap().has(&applied));
        assert!(file.reload().is_err());
        let (confirmed, outcome) = check().unwrap();
        assert_eq!(confirmed, saved.file);
        assert_eq!(outcome, FileOutcome::ConfirmedAfterLoss("lost".into()));
        assert_eq!(outcome.not_synced().as_deref(), Some("lost"));

        // A redirected session file is still refused, even with identical settings.
        fs::remove_file(&link).unwrap();
        symlink("first", &link).unwrap();
        fs::rename(&path, directory.path().join("other.toml")).unwrap();
        symlink("other.toml", &path).unwrap();
        assert!(SessionFile::read(&path).unwrap().has(&applied));
        assert!(check().is_err());
    }
}
