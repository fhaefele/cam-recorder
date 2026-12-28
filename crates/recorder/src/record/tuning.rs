//! The session owner alone runs the settings state machine. HTTP only
//! exchanges messages and reads published snapshots.
mod change;
mod file;
mod pool;
mod return_pool;

use super::{
    log::Log,
    preflight::{ActivePool, PoolUse, Preflight},
};
use crate::Controls;
use cam_recorder_camera_supervisor::CameraProcess;
use cam_recorder_config::{LoadedSession, RequestedSession};
use cam_recorder_events::{
    ErrorType, EventBody, HostNanos, Notice, RejectionReason, TuningOperationFailed,
};
use cam_recorder_session::{Admission, Disposition, Ended, Problem, RestartPurpose, Session};
use cam_recorder_tuning::{
    Action, CameraAction, CameraActionId, CameraState, CameraTask, Committed, LastingActionId,
    Limits, NotStarted, Phase, RecoveryId, RunId, Trial, Tuning,
};
use cam_recorder_tuning_web::{Owner, Routes, Service, connect};
use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

type Recording<'a, 'b> = Session<&'a mut Log<'b>>;

// These two handles never leave the owner thread. Admission is called
// inside Session, between control turns. Never wait for a lock, even on
// accidental reentry.
#[derive(Clone)]
struct Gate(Arc<Mutex<State>>);

struct State {
    tuning: Tuning,
    restart: Option<CameraActionId>,
    installing: Option<(CameraActionId, RestartPurpose)>,
}

impl Gate {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0
            .try_lock()
            .expect("only the session owner can access tuning")
    }
}

impl Admission for Gate {
    fn started(&mut self, purpose: RestartPurpose, number: u32) -> bool {
        let mut state = self.state();
        let Some((id, expected)) = state.installing.take() else {
            return false;
        };
        if purpose != expected {
            return false;
        }
        match purpose {
            RestartPurpose::Apply => {
                matches!(state.tuning.committed(id, Ok(number)), Committed::InEffect)
            }
            RestartPurpose::Preview(camera) if state.tuning.current().number == number => {
                state.tuning.preview_started(id, Ok(())).is_none()
                    && state.tuning.status().cameras == CameraState::Previewing(camera)
            }
            RestartPurpose::Restore if state.tuning.current().number == number => {
                state.tuning.resumed(id, Ok(()));
                state.tuning.status().cameras == CameraState::Verified
            }
            _ => false,
        }
    }

    fn waiting_for_input(&mut self) {
        let mut state = self.state();
        if let Some(id) = state.restart {
            state.tuning.waiting_for_input(id);
        }
    }

    fn ready(&mut self, now: HostNanos) -> bool {
        let mut state = self.state();
        state
            .restart
            .take()
            .is_some_and(|id| state.tuning.ready(id, now))
    }

    fn may_record(&self, detected: HostNanos) -> Result<u32, RejectionReason> {
        self.state().tuning.may_record(detected)
    }
}

struct Change {
    purpose: RestartPurpose,
    id: CameraActionId,
    operation: String,
    requested: Box<RequestedSession>,
}

struct Active {
    gate: Gate,
    owner: Owner,
    drain: Option<LastingActionId>,
    recovery: Option<RecoveryId>,
    resume: Option<CameraActionId>,
    lock: Option<String>,
    check: Preflight,
    pool: ActivePool,
    checking: Option<Change>,
    allocator: pool::Allocator,
    next: Option<CameraAction>,
    refused: Option<String>,
    spare: Option<cam_recorder_images::ImagePool>,
}

#[derive(Default)]
pub(super) struct Controller(Option<Active>);

impl Controller {
    pub fn connect(
        session: &mut Recording<'_, '_>,
        run: RunId,
        loaded: &LoadedSession,
        trial: &Trial,
        limits: Limits,
        pool: ActivePool,
        events: &mut Vec<EventBody>,
    ) -> Option<(Self, Routes)> {
        let start = || -> Result<_, String> {
            let (tuning, restart) = Tuning::new(run, loaded.session.clone(), trial, limits)
                .map_err(|e| e.to_string())?;
            let (routes, owner) = connect(&tuning, loaded.clone()).map_err(|e| e.to_string())?;
            let check = Preflight::new().map_err(|e| e.to_string())?;
            let allocator = pool::Allocator::new().map_err(|e| e.to_string())?;
            let gate = Gate(Arc::new(Mutex::new(State {
                tuning,
                restart: Some(restart.id),
                installing: None,
            })));
            session
                .set_admission(gate.clone())
                .map_err(|e| e.to_string())?;
            Ok((
                Active {
                    gate,
                    owner,
                    check,
                    pool,
                    drain: None,
                    recovery: None,
                    resume: None,
                    lock: None,
                    checking: None,
                    allocator,
                    next: None,
                    refused: None,
                    spare: None,
                },
                routes,
            ))
        };
        match start() {
            Ok((active, routes)) => Some((Self(Some(active)), routes)),
            Err(error) => {
                events.push(EventBody::Notice(Notice {
                    message: format!("Camera tuning is unavailable: {error}"),
                }));
                None
            }
        }
    }

    pub fn capture(
        &mut self,
        session: &mut Recording<'_, '_>,
        process: CameraProcess<'_>,
        controls: &Controls<'_>,
    ) -> Ended {
        match &mut self.0 {
            Some(active) => session.capture_with_control(
                process,
                &controls.inputs,
                controls.signals,
                |session| active.turn(session),
            ),
            None => session.capture_with_signals(process, &controls.inputs, controls.signals),
        }
    }

    pub fn service(&mut self, session: &mut Recording<'_, '_>) {
        if let Some(active) = &mut self.0 {
            active.turn(session);
        }
    }

    pub fn lost(&mut self, reason: &str) {
        let Some(active) = &mut self.0 else { return };
        active.check.cancel();
        active.checking = None;
        active.next = None;
        active.refused = None;
        active.lock = None;
        active.resume = None;
        let mut state = active.gate.state();
        state.installing = None;
        if let Some(id) = state.restart.take() {
            let _ = state.tuning.restart_failed(id, reason.into());
        }
        active.recovery = state.tuning.cameras_lost(reason);
    }

    pub fn recovered(&mut self, trial: &Trial) -> bool {
        let Some(active) = &mut self.0 else {
            return true;
        };
        let mut state = active.gate.state();
        let Some(action) = active
            .recovery
            .take()
            .and_then(|id| state.tuning.recovered(id, trial))
        else {
            return false;
        };
        match action.task {
            CameraTask::Restart => state.restart = Some(action.id),
            CameraTask::Resume => active.resume = Some(action.id),
            _ => return false,
        }
        true
    }

    pub fn stop(&mut self, session: &mut Recording<'_, '_>) {
        if let Some(active) = &mut self.0 {
            active.check.cancel();
            // Only called after camera cleanup. Refuse new commands before
            // collecting any remaining file results.
            active.gate.state().tuning.stop();
            let current = active.gate.state().tuning.current().number;
            finish_files(
                current,
                Instant::now() + Duration::from_millis(250),
                || {
                    let mut state = active.gate.state();
                    let service = active.owner.service(&mut state.tuning, Instant::now());
                    (service, active.owner.file_pending())
                },
                |body| session.announce(body),
            );
        }
    }
}

/// Service once even when idle to publish the stopped state. An overdue
/// notification may still be followed by the actual result.
fn finish_files(
    current: u32,
    deadline: Instant,
    mut poll: impl FnMut() -> (Option<Service>, bool),
    mut announce: impl FnMut(EventBody),
) {
    loop {
        let (service, pending) = poll();
        if let Some(Service::File(event)) = service {
            for body in file::events(event, current) {
                announce(body);
            }
        }
        if !pending {
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(5)));
    }
    announce(EventBody::Notice(Notice {
        message: "A settings file operation has not returned. Check the file before the next run."
            .into(),
    }));
}

impl Active {
    fn turn(&mut self, session: &mut Recording<'_, '_>) {
        if session.tuning_drained()
            && let Some(id) = self.drain.take()
        {
            assert!(self.gate.state().tuning.drained(id));
        }
        if session.images_started()
            && let Some(id) = self.resume.take()
        {
            self.gate.state().tuning.resumed(id, Ok(()));
        }
        if let Some(answer) = self.check.poll()
            && let Some(change) = self.checking.take()
        {
            self.checked(session, change, answer);
        }
        let service = self
            .owner
            .service(&mut self.gate.state().tuning, Instant::now());
        match service {
            Some(Service::File(event)) => {
                let current = self.gate.state().tuning.current().number;
                for body in file::events(event, current) {
                    session.announce(body);
                }
            }
            Some(Service::Action(Action::Lasting(order))) => {
                self.lock = None;
                self.drain = Some(order.id);
                session.begin_tuning();
            }
            Some(Service::Action(Action::Cameras(action))) => {
                let status = self.gate.state().tuning.status();
                let operation = status.operation.expect("camera command").id;
                match action.task {
                    CameraTask::Restart => {
                        self.gate.state().restart = Some(action.id);
                        self.lock = Some(operation);
                    }
                    CameraTask::Configure(requested) => {
                        self.configure(session, status.phase, action.id, operation, requested);
                    }
                    _ => unreachable!("only a configuration or a restart can begin at a browser"),
                }
            }
            None => {}
        }
        // A directory operation may outlive its ticket or time limit.
        // Another Unlock can cancel this pending Lock while it is blocked.
        if let Some(operation) = &self.lock
            && session.tuning_drained()
            && !session.directory_busy()
            && session.retire_for_tuning(RestartPurpose::Lock, operation.clone())
        {
            self.lock = None;
        }
    }

    fn configure(
        &mut self,
        session: &mut Recording<'_, '_>,
        phase: Phase,
        id: CameraActionId,
        operation: String,
        requested: Box<RequestedSession>,
    ) {
        let target = self.gate.state().tuning.preview_camera();
        let purpose = match (phase, target, session.previewing()) {
            (Phase::Applying, None, false) => RestartPurpose::Apply,
            (Phase::ChangingPreview, Some(camera), false) => RestartPurpose::Preview(camera),
            (Phase::ChangingPreview, None, true) => {
                // EndRegionEdit restores the original request, including any
                // rounding. Like a rollback it must never use the edited draft.
                let current = *requested == self.gate.state().tuning.current().requested;
                if current && session.retire_for_tuning(RestartPurpose::Restore, operation) {
                    self.next = Some(CameraAction {
                        id,
                        task: CameraTask::Configure(requested),
                    });
                } else {
                    session.fail(Problem {
                        kind: ErrorType::Acquisition,
                        message: "Cannot restore the recording revision after region editing."
                            .into(),
                    });
                }
                return;
            }
            _ => {
                session.fail(Problem {
                    kind: ErrorType::Acquisition,
                    message: "The camera settings command does not match the active acquisition."
                        .into(),
                });
                return;
            }
        };
        let change = Change {
            purpose,
            id,
            operation,
            requested,
        };
        let result = if session.tuning_drained() {
            let state = self.gate.state();
            let current = state.tuning.current();
            PoolUse::for_change(
                change.purpose,
                &current.requested,
                session.sink_mut().live.player_running(),
            )
            .and_then(|usage| {
                self.check.start(
                    &current.applied,
                    &change.requested,
                    state.tuning.limits(),
                    self.pool,
                    usage,
                )
            })
        } else {
            Err("Wait for the current acquisition before changing camera settings.".into())
        };
        match result {
            Ok(()) => self.checking = Some(change),
            Err(reason) => self.refuse(session, change, reason),
        }
    }

    fn refuse(&self, session: &mut Recording<'_, '_>, change: Change, reason: String) {
        let mut state = self.gate.state();
        let action = match change.purpose {
            RestartPurpose::Preview(_) => "roi-context",
            _ => "apply",
        };
        let next = state
            .tuning
            .configured(change.id, Err(NotStarted(reason.clone())));
        assert!(next.is_none());
        drop(state);
        session.announce(EventBody::TuningOperationFailed(TuningOperationFailed {
            operation: change.operation,
            action: action.into(),
            message: reason,
            diagnostic: None,
        }));
    }

    fn checked(
        &mut self,
        session: &mut Recording<'_, '_>,
        change: Change,
        result: Result<cam_recorder_budget::Budget, String>,
    ) {
        match result {
            Err(reason) => self.refuse(session, change, reason),
            Ok(_) if session.retire_for_tuning(change.purpose, change.operation.clone()) => {
                self.next = Some(CameraAction {
                    id: change.id,
                    task: CameraTask::Configure(change.requested),
                });
            }
            Ok(_) => self.refuse(
                session,
                change,
                "The session is still finishing previous work.".into(),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cam_recorder_tuning_web::{FileEvent, FileOutcome};

    fn save(outcome: FileOutcome, late: bool) -> Option<Service> {
        Some(Service::File(FileEvent {
            operation: "save-at-stop".into(),
            action: "save",
            revision: 3,
            late,
            outcome,
        }))
    }

    fn shutdown(
        deadline: Instant,
        polls: impl IntoIterator<Item = (Option<Service>, bool)>,
    ) -> Vec<EventBody> {
        let mut polls = polls.into_iter();
        let mut events = Vec::new();
        finish_files(
            3,
            deadline,
            || polls.next().unwrap(),
            |body| events.push(body),
        );
        assert!(polls.next().is_none(), "{events:?}");
        events
    }

    #[test]
    fn shutdown_logs_a_save_that_returns_after_the_first_poll() {
        let saved = save(FileOutcome::Overwritten { not_synced: None }, false);
        let deadline = Instant::now() + Duration::from_secs(5);
        let events = shutdown(deadline, [(None, true), (saved, false)]);
        assert!(
            matches!(events.as_slice(), [EventBody::TuningOverwrite(_)]),
            "{events:?}"
        );
    }

    #[test]
    fn shutdown_reports_both_an_overdue_save_and_its_late_result() {
        let overdue = save(FileOutcome::Overdue("still saving".into()), false);
        let saved = save(FileOutcome::Overwritten { not_synced: None }, true);
        let deadline = Instant::now() + Duration::from_secs(5);
        let events = shutdown(deadline, [(overdue, true), (saved, false)]);
        let [
            EventBody::TuningOperationFailed(_),
            EventBody::TuningOverwrite(_),
            EventBody::Notice(notice),
        ] = events.as_slice()
        else {
            panic!("{events:?}");
        };
        assert!(
            notice.message.contains("Late result for save"),
            "{events:?}"
        );
    }

    #[test]
    fn shutdown_warns_only_for_work_still_pending_at_the_deadline() {
        assert!(shutdown(Instant::now(), [(None, false)]).is_empty());
        let events = shutdown(Instant::now(), [(None, true)]);
        let [EventBody::Notice(notice)] = events.as_slice() else {
            panic!("{events:?}");
        };
        assert!(
            notice
                .message
                .contains("Check the file before the next run")
        );
    }
}
