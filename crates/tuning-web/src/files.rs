//! One worker keeps the operator's original file, including its comments and link checks.

use std::{
    io,
    panic::catch_unwind,
    sync::{
        Arc, Weak,
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use cam_recorder_config::{AppliedSession, LoadedSession};
use cam_recorder_session_file::{Export, SaveProblem, SessionFile};
use cam_recorder_tuning::{FileContent, FileProblem, LastingActionId, Tuning};

type FileResult<T> = Result<T, FileProblem>;
type Updated = FileResult<(SessionFile, Option<String>)>;

pub(super) enum Work {
    Save(Box<AppliedSession>),
    Reload,
    Export(Box<AppliedSession>, Arc<SyncSender<Export>>),
}

pub(crate) struct Files {
    orders: SyncSender<Work>,
    results: Receiver<FileResult<FileContent>>,
    pub(super) pending: Option<(LastingActionId, Option<Instant>)>,
    exporting: Weak<SyncSender<Export>>,
}

impl Files {
    pub fn start(loaded: LoadedSession) -> io::Result<Self> {
        let mut file = SessionFile::from(loaded);
        // One place for Save or Reload, one for Export, even if a browser leaves.
        let (orders, work) = mpsc::sync_channel(2);
        let (done, results) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("tuning files".into())
            .spawn(move || {
                for order in work {
                    let result = match order {
                        Work::Export(applied, reply) => {
                            let _ = reply.try_send(Export::new(&applied));
                            continue;
                        }
                        Work::Reload => file.reload().map(|next| (next, None)).map_err(|e| {
                            // A diagnostic can quote part of a multi-megabyte file.
                            let mut reason = e.to_string();
                            reason.truncate(reason.floor_char_boundary(4096));
                            FileProblem::Unknown(reason)
                        }),
                        Work::Save(applied) => save(&file, &applied),
                    };
                    let result = result.map(|(next, not_synced)| {
                        file = next;
                        FileContent {
                            settings: file.session().clone(),
                            not_synced,
                        }
                    });
                    if done.send(result).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            orders,
            results,
            pending: None,
            exporting: Weak::new(),
        })
    }

    pub fn export(&mut self, tuning: &Tuning, reply: SyncSender<Export>) {
        if self.exporting.upgrade().is_none() {
            let reply = Arc::new(reply);
            self.exporting = Arc::downgrade(&reply);
            let applied = Box::new(tuning.current().applied.clone());
            let _ = self.orders.try_send(Work::Export(applied, reply));
        }
    }

    pub fn submit(&mut self, id: LastingActionId, work: Work, now: Instant) {
        // Tuning allows only one outstanding file action.
        self.pending = Some((id, Some(now)));
        let _ = self.orders.try_send(work);
    }

    pub fn service(&mut self, tuning: &mut Tuning, now: Instant) {
        let Some((id, start)) = self.pending else {
            return;
        };
        let result = match self.results.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(FileProblem::Unknown("the file worker stopped".into()))
            }
            Err(mpsc::TryRecvError::Empty) => {
                if start.is_some_and(|start| {
                    now.saturating_duration_since(start) >= Duration::from_secs(5)
                }) {
                    self.pending = Some((id, None));
                    tuning.file_overdue(
                        id,
                        "no answer from the session file after five seconds".into(),
                    );
                }
                return;
            }
        };
        self.pending = None;
        tuning.file_done(id, result);
    }
}

fn save(file: &SessionFile, applied: &AppliedSession) -> Updated {
    let message = match catch_unwind(|| file.save(applied, SystemTime::now())) {
        Ok(Ok(saved)) => return Ok((saved.file, saved.not_synced.map(|e| e.to_string()))),
        Ok(Err(e)) if e.problem.is_file_as_known() => {
            return Err(FileProblem::AsKnown(e.to_string()));
        }
        Ok(Err(e)) if matches!(e.problem, SaveProblem::Uncertain(_)) => e.to_string(),
        Ok(Err(e)) => return Err(FileProblem::Unknown(e.to_string())),
        Err(_) => "the save ended without an answer".into(),
    };
    after_lost_answer(file, applied, message)
}

fn after_lost_answer(file: &SessionFile, applied: &AppliedSession, message: String) -> Updated {
    if let Some(next) = file.confirm_save(applied) {
        return Ok((next, Some(message)));
    }
    Err(FileProblem::Unknown(message))
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use super::*;
    use crate::tests::support;
    use cam_recorder_tuning::{RefusalReason, Request};

    #[test]
    fn a_late_reload_does_not_replace_a_new_edit() {
        let (orders, work) = mpsc::sync_channel(2);
        let (done, results) = mpsc::sync_channel(1);
        let mut files = Files {
            orders,
            results,
            pending: None,
            exporting: Weak::new(),
        };
        let mut rig = support::Rig::unlocked();
        let reload = rig.begin_lasting(Request::Reload);
        let start = Instant::now();
        files.submit(reload.id, Work::Reload, start);
        assert!(matches!(work.try_recv(), Ok(Work::Reload)));
        let later = start + Duration::from_secs(5);
        files.service(&mut rig.tuning, later);
        assert_eq!(rig.refused(Request::Save), RefusalReason::Busy);
        rig.stage(|draft| draft.frame_rate_hz = 80.0);
        done.send(Ok(FileContent {
            settings: support::session(),
            not_synced: None,
        }))
        .unwrap();
        files.service(&mut rig.tuning, later);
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
        assert_eq!(check().unwrap(), (saved.file, Some("lost".into())));

        // A redirected session file is still refused, even with identical settings.
        fs::remove_file(&link).unwrap();
        symlink("first", &link).unwrap();
        fs::rename(&path, directory.path().join("other.toml")).unwrap();
        symlink("other.toml", &path).unwrap();
        assert!(SessionFile::read(&path).unwrap().has(&applied));
        assert!(check().is_err());
    }
}
