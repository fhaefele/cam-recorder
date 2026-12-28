//! A planned replacement and its possible reversal share the session's
//! normal retirement path. Never launch while the previous process or its
//! cleanup can still be using the board.
use super::{
    Active, ActivePool, CameraAction, CameraTask, Committed, Disposition, Ended, PoolUse,
    Recording, RestartPurpose, Trial, pool,
};
use crate::{
    Controls,
    record::{budget::RecoveryBudget, readback, recovery::Recovery, startup},
};
use cam_recorder_camera_protocol::{OpenRequest, Opened};
use cam_recorder_camera_supervisor::{CameraProcess, Event, Outputs, Supervisor};
use cam_recorder_config::{AppliedSession, RequestedSession};
use cam_recorder_events::{ErrorType, EventBody, Notice};
use cam_recorder_images::ImagePool;
use cam_recorder_requests::MonotonicNanos;
use cam_recorder_session::Problem;
use std::{
    thread,
    time::{Duration, Instant},
};

const TURN: Duration = Duration::from_millis(10);

fn now() -> u64 {
    MonotonicNanos::now().0
}

enum Failure {
    Stopped,
    Refused(String),
    Unsafe(String),
}

fn unsafe_end(error: impl ToString) -> Failure {
    Failure::Unsafe(error.to_string())
}

fn fail(session: &mut Recording<'_, '_>, message: impl ToString) {
    session.fail(Problem {
        kind: ErrorType::Hardware,
        message: message.to_string(),
    });
}

struct Attempt<'a, 'b, 'c, 'd> {
    active: &'a mut Active,
    session: &'a mut Recording<'b, 'c>,
    controls: &'a Controls<'d>,
    purpose: RestartPurpose,
}

impl Recovery {
    pub(in crate::record) fn replace(
        &mut self,
        session: &mut Recording<'_, '_>,
        supervisor: &mut Supervisor,
        controls: &Controls<'_>,
        outputs: &mut Outputs,
        purpose: RestartPurpose,
        images: Option<ImagePool>,
    ) -> Option<Ended> {
        let Some(active) = &mut self.tuning.0 else {
            fail(session, "A settings change has no controller.");
            return None;
        };
        if let Some(images) = images {
            if active.spare.is_some() {
                fail(session, "The session returned two image pools.");
                return None;
            }
            active.spare = Some(images);
        }
        let mut attempt = Attempt {
            active,
            session,
            controls,
            purpose,
        };
        let request = match attempt.request(&mut self.budget) {
            Ok(request) => request,
            Err(Failure::Stopped) => return None,
            Err(Failure::Unsafe(reason) | Failure::Refused(reason)) => {
                fail(attempt.session, reason);
                return None;
            }
        };
        if let Err(error) = supervisor.recheck() {
            fail(attempt.session, error);
            return None;
        }
        if attempt.step().is_err() {
            return None;
        }
        let mut process = match supervisor.start() {
            Ok(process) => process,
            Err(error) => {
                attempt.session.sink_mut().launch_failed(&error);
                fail(attempt.session, error);
                return None;
            }
        };
        *outputs = Outputs::Unknown;
        if attempt.step().is_err() {
            return Some(attempt.session.close_before_open(process));
        }
        let at = now();
        if !self.budget.start(at, at) {
            fail(attempt.session, "The camera opening limit changed.");
            return Some(attempt.session.close_before_open(process));
        }
        if attempt.session.opening(&process).is_err() {
            return Some(attempt.session.close_before_open(process));
        }
        let (id, requested) = request;
        let result = attempt.prepare(&mut process, id, &requested, &self.facts);
        let candidate = match result {
            Ok(facts) => facts,
            Err(failure) => {
                let stopping = matches!(failure, Failure::Stopped);
                if !stopping {
                    // Retirement can be clean even though the candidate failed.
                    attempt.session.sink_mut().opening_failed();
                }
                let cancel_open =
                    stopping && process.opened().is_none() && process.refusal().is_none();
                match failure {
                    Failure::Unsafe(reason) => fail(attempt.session, reason),
                    Failure::Refused(reason) if attempt.can_restore() => {
                        attempt.active.refused = Some(reason);
                    }
                    Failure::Refused(reason) => fail(attempt.session, reason),
                    Failure::Stopped => {}
                }
                let end = if cancel_open {
                    process.abort()
                } else {
                    process.finish()
                };
                for event in &end.events {
                    if let Event::Opened(Err(error)) = event {
                        fail(attempt.session, error);
                    }
                }
                return Some(Ended { process: end });
            }
        };
        let ended = self.tuning.capture(session, process, controls);
        // No recovery or further replacement can start until capture returns.
        // A failed Start leaves the controller on its previous revision.
        if let Some((number, facts)) = candidate
            && self
                .tuning
                .0
                .as_ref()
                .is_some_and(|active| active.gate.state().tuning.current().number == number)
        {
            self.facts = facts;
            self.loaded.session = *requested;
        }
        Some(ended)
    }
}

impl Attempt<'_, '_, '_, '_> {
    fn can_restore(&self) -> bool {
        matches!(
            self.purpose,
            RestartPurpose::Apply | RestartPurpose::Preview(_)
        )
    }

    fn step(&mut self) -> Result<(), Failure> {
        let began = Instant::now();
        loop {
            if self.session.service(&self.controls.inputs) != Disposition::Replacing(self.purpose) {
                return Err(Failure::Stopped);
            }
            if !self.controls.signals.is_stopping() {
                self.active.turn(self.session);
                return Ok(());
            }
            if began.elapsed() >= Duration::from_secs(1) {
                fail(
                    self.session,
                    "The stop signal did not reach the input queue.",
                );
                return Err(Failure::Stopped);
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn request(
        &mut self,
        budget: &mut RecoveryBudget,
    ) -> Result<(super::CameraActionId, Box<RequestedSession>), Failure> {
        if let Some(reason) = self.active.refused.take() {
            self.session
                .restore_after_refusal(reason)
                .map_err(unsafe_end)?;
            self.purpose = RestartPurpose::Restore;
        }
        // A clean refusal by Start moves the session into Restore only
        // after the failed acquisition has stopped and released the board.
        if self.purpose == RestartPurpose::Restore && self.active.next.is_none() {
            self.rollback("The cameras refused to start with the proposed settings.")?;
        }
        let Some(CameraAction {
            id,
            task: CameraTask::Configure(requested),
        }) = self.active.next.take()
        else {
            return Err(unsafe_end("The pending camera settings are missing."));
        };
        let at = now();
        let next = budget
            .next(at, at)
            .ok_or_else(|| unsafe_end("The opening limit was reached."))?;
        let wait = Duration::from_nanos(next - at);
        if wait > Duration::from_secs(1) {
            self.session.announce(EventBody::Notice(Notice {
                message: format!(
                    "Opening the camera group in {:.1} seconds.",
                    wait.as_secs_f64()
                ),
            }));
        }
        let began = Instant::now();
        loop {
            self.step()?;
            let withdrawn = self.session.sink_mut().live.withdrawn();
            if !withdrawn && began.elapsed() > Duration::from_secs(2) {
                return Err(unsafe_end("Live did not return the previous image pool."));
            }
            if withdrawn && now() >= next {
                return Ok((id, requested));
            }
            thread::sleep(TURN);
        }
    }

    fn rollback(&mut self, reason: &str) -> Result<(), Failure> {
        let mut state = self.active.gate.state();
        // The session has already moved to Restore after a clean Start
        // refusal. Use the original action to report what failed.
        let Some((id, purpose)) = state.installing.take() else {
            return Err(unsafe_end("The proposed settings are missing."));
        };
        let next = match purpose {
            RestartPurpose::Apply => match state.tuning.committed(id, Err(reason.into())) {
                Committed::TakeBack(action) => Some(action),
                _ => None,
            },
            RestartPurpose::Preview(_) => state.tuning.preview_started(id, Err(reason.into())),
            _ => None,
        };
        self.active.next =
            Some(next.ok_or_else(|| unsafe_end("Cannot restore the verified camera settings."))?);
        Ok(())
    }

    fn prepare(
        &mut self,
        process: &mut CameraProcess<'_>,
        id: super::CameraActionId,
        requested: &RequestedSession,
        facts: &startup::Facts,
    ) -> Result<Option<(u32, startup::Facts)>, Failure> {
        process
            .open(OpenRequest::from(requested.settings()))
            .map_err(unsafe_end)?;
        let reply = loop {
            self.step()?;
            match process.next(Instant::now() + TURN).map_err(unsafe_end)? {
                Some(Event::Opened(reply)) => break reply,
                Some(_) => {
                    return Err(unsafe_end(
                        "Unexpected evidence before the camera group opened.",
                    ));
                }
                None => {}
            }
        };
        // A failed settings check can request an immediate restore. Never
        // ask the controller to do that on different hardware.
        self.session
            .check_tuning_identity(process)
            .map_err(unsafe_end)?;
        let observed = match &reply {
            Ok(opened) => readback::trial(&opened.applied, &opened.cameras, opened.board_hz),
            Err(error) => {
                let rejected = process
                    .refusal()
                    .and_then(|r| r.readback.as_deref())
                    .map(|r| readback::trial(&r.applied, &r.cameras, r.board_hz));
                // A seemingly adequate partial report cannot override
                // the driver's refusal to open this group.
                rejected
                    .filter(|trial| {
                        cam_recorder_tuning::judge(
                            requested,
                            trial,
                            self.active.gate.state().tuning.limits(),
                        )
                        .is_err()
                    })
                    .unwrap_or_else(|| Trial::unknown(error.to_string()))
            }
        };
        let action = self
            .active
            .gate
            .state()
            .tuning
            .configured(id, Ok(observed))
            .ok_or_else(|| unsafe_end("The cameras could not confirm the previous revision."))?;
        if matches!(action.task, CameraTask::Configure(_)) && self.can_restore() {
            self.active.next = Some(action);
            let reason = reply.err().map_or_else(
                || "The camera readback differs from the proposed settings.".to_owned(),
                |error| error.to_string(),
            );
            return Err(Failure::Refused(reason));
        }
        let opened = reply.map_err(unsafe_end)?;
        let applied = match (self.purpose, action.task) {
            (RestartPurpose::Apply, CameraTask::Commit(revision))
                if revision.requested == *requested =>
            {
                revision.applied
            }
            (RestartPurpose::Preview(target), CameraTask::Preview { camera, settings })
                if target == camera =>
            {
                *settings
            }
            (RestartPurpose::Restore, CameraTask::Resume) => {
                self.active.gate.state().tuning.current().applied.clone()
            }
            _ => {
                return Err(unsafe_end(
                    "Unexpected settings action after camera verification.",
                ));
            }
        };
        self.active.gate.state().installing = Some((action.id, self.purpose));
        let result = self.stage(process, &opened, requested, &applied, facts);
        match &result {
            Err(Failure::Refused(reason)) if self.can_restore() => self.rollback(reason)?,
            Err(Failure::Refused(reason) | Failure::Unsafe(reason))
                if self.purpose == RestartPurpose::Restore =>
            {
                let mut state = self.active.gate.state();
                if let Some((id, RestartPurpose::Restore)) = state.installing.take() {
                    state.tuning.resumed(id, Err(reason.clone()));
                }
            }
            _ => {}
        }
        result
    }

    fn stage(
        &mut self,
        process: &mut CameraProcess<'_>,
        opened: &Opened,
        requested: &RequestedSession,
        applied: &AppliedSession,
        facts: &startup::Facts,
    ) -> Result<Option<(u32, startup::Facts)>, Failure> {
        self.step()?;
        let usage = PoolUse::for_change(
            self.purpose,
            &self.active.gate.state().tuning.current().requested,
            self.session.sink_mut().live.player_running(),
        )
        .map_err(Failure::Refused)?;
        self.active
            .allocator
            .start(requested, applied, opened, self.active.spare.take(), usage)
            .map_err(unsafe_end)?;
        let pool = loop {
            self.step()?;
            match self.active.allocator.poll() {
                Some(Ok(pool)) => break pool,
                Some(Err(pool::Failure::Refused(error))) => return Err(Failure::Refused(error)),
                Some(Err(pool::Failure::Fatal(error))) => return Err(Failure::Unsafe(error)),
                None => thread::sleep(TURN),
            }
        };
        self.active.pool = ActivePool::from(&pool);
        self.active.spare = Some(pool);
        let (route, events, revision, candidate) = match self.purpose {
            RestartPurpose::Apply => {
                let number = self
                    .active
                    .gate
                    .state()
                    .tuning
                    .current()
                    .number
                    .checked_add(1)
                    .ok_or_else(|| {
                        Failure::Refused("No further settings revisions are available.".into())
                    })?;
                let mut save = self
                    .session
                    .save_snapshot(number, applied.clone(), Duration::from_secs(5))
                    .map_err(Failure::Refused)?;
                let snapshot = loop {
                    self.step()?;
                    if let Some(result) = save.poll() {
                        break result.map_err(Failure::Refused)?;
                    }
                    thread::sleep(TURN);
                };
                let candidate = facts
                    .candidate(
                        requested.clone(),
                        applied.clone(),
                        &snapshot,
                        opened,
                        self.session.capacity(),
                    )
                    .map_err(|error| Failure::Refused(error.reason))?;
                (
                    candidate.route,
                    candidate.events,
                    Some(candidate.revision),
                    Some((snapshot.revision, candidate.facts)),
                )
            }
            RestartPurpose::Preview(camera) => {
                let (route, events, revision) = facts
                    .preview(camera, requested, applied, opened)
                    .map_err(|error| Failure::Refused(error.reason))?;
                (route, events, Some(revision), None)
            }
            RestartPurpose::Restore => {
                let (route, events) = facts
                    .replacement(applied, opened, self.session.capacity())
                    .map_err(|error| unsafe_end(error.reason))?;
                (route, events, None, None)
            }
            RestartPurpose::Lock => {
                return Err(unsafe_end("Lock must keep the original camera process."));
            }
        };
        self.step()?;
        for message in &opened.warnings {
            self.session.announce(EventBody::Notice(Notice {
                message: message.clone(),
            }));
        }
        process
            .hand_over(self.active.spare.take().expect("allocated image pool"))
            .map_err(unsafe_end)?;
        let live = &mut self.session.sink_mut().live;
        match self.purpose {
            RestartPurpose::Apply => live.prepare_change(applied),
            RestartPurpose::Preview(_) => live.prepare_preview(applied),
            RestartPurpose::Restore => live.prepare_return(applied),
            RestartPurpose::Lock => unreachable!("checked before handing over the pool"),
        }
        self.session
            .replace_for_tuning(process, opened, &route, revision, events)
            .map_err(unsafe_end)?;
        Ok(candidate)
    }
}
