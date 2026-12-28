//! Replace an acquisition without replacing the session or its writers.
//! Only a temporary sensor view needs a different image pool on return.

use super::{
    budget::RecoveryBudget, connected::unsafe_outputs, log::Log, readback, startup,
    tuning::Controller,
};
use crate::{Controls, hardware::problem};
use cam_recorder_camera_protocol::{CameraError, OpenRequest, Opened};
use cam_recorder_camera_supervisor::{CameraProcess, Event, Outputs, Supervisor};
use cam_recorder_config::LoadedSession;
use cam_recorder_events::{ErrorType, EventBody, Notice};
use cam_recorder_images::ImagePool;
use cam_recorder_requests::MonotonicNanos;
use cam_recorder_session::{Disposition, Ended, Problem, Session};
use std::{
    thread,
    time::{Duration, Instant},
};

const TURN: Duration = Duration::from_millis(10);
const EXHAUSTED: &str = "The cameras could not be reopened within the recovery limit.";

pub(super) struct Recovery {
    pub budget: RecoveryBudget,
    pub tuning: Controller,
    pub loaded: LoadedSession,
    pub facts: startup::Facts,
}

type Recording<'a, 'b> = Session<&'a mut Log<'b>>;

fn now() -> u64 {
    MonotonicNanos::now().0
}

fn fail(session: &mut Recording<'_, '_>, kind: ErrorType, message: impl ToString) {
    session.fail(Problem {
        kind,
        message: message.to_string(),
    });
}

/// A signal can be ahead of its message, or behind a batch of key presses.
/// Never begin another operation while its message is on the way.
fn continuing(
    session: &mut Recording<'_, '_>,
    controls: &Controls<'_>,
    tuning: &mut Controller,
) -> bool {
    let began = Instant::now();
    loop {
        if session.service(&controls.inputs) != Disposition::Recovering {
            return false;
        }
        if !controls.signals.is_stopping() {
            tuning.service(session);
            return session.disposition() == Disposition::Recovering;
        }
        if began.elapsed() >= Duration::from_secs(1) {
            fail(
                session,
                ErrorType::Io,
                "The stop signal did not reach the input queue.",
            );
            return false;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

/// The camera program can finish cleanly even when opening failed.
enum Opening {
    Ready,
    Cancelled,
    Retry(String),
    /// A missing camera was reported while the open was being aborted.
    StoppedMissing(String),
    /// An ordinary acquisition error must not mask a failed release.
    Deferred(String),
    /// The session already knows about this failure.
    Failed,
}

fn classify_open_error(error: &CameraError, hardware: impl FnOnce(&CameraError)) -> Opening {
    match error {
        CameraError::CamerasMissing { .. } => Opening::Retry(error.to_string()),
        CameraError::Failed(_) => Opening::Deferred(error.to_string()),
        _ => {
            hardware(error);
            Opening::Failed
        }
    }
}

// A stop can win the race with a reply already in the socket. abort() drains
// it into the end report. Keep a failure, but never start or retry this open.
fn interrupted(reason: Opening, events: &[Event], hardware: impl FnOnce(&CameraError)) -> Opening {
    for event in events {
        if let Event::Opened(Err(error)) = event {
            return match classify_open_error(error, hardware) {
                Opening::Retry(message) => Opening::StoppedMissing(message),
                failure => failure,
            };
        }
    }
    reason
}

impl Recovery {
    pub fn run(
        &mut self,
        session: &mut Recording<'_, '_>,
        supervisor: &mut Supervisor,
        controls: &Controls<'_>,
        outputs: &mut Outputs,
        mut ended: Ended,
    ) {
        // A missing camera leaves the pool here. A completed acquisition
        // returns it only after the previous process has stopped using it.
        let mut pool = None;
        let mut opening = Opening::Ready;
        let mut schedule = Schedule::default();
        loop {
            *outputs = ended.process.outputs;
            let cleanup = supervisor.settle();
            if let Some(message) = cleanup.and_then(problem) {
                session.announce(unsafe_outputs(message));
            }
            if let Some(failure) = cleanup
                .and_then(|end| end.report.as_ref().ok())
                .and_then(super::log::release_failure)
            {
                session.announce(failure);
            }
            let open_error = !matches!(opening, Opening::Ready | Opening::Cancelled);
            session.sink_mut().end(&ended.process, open_error);
            if let Some(end) = cleanup {
                session
                    .sink_mut()
                    .cleanup_output(&end.output, !end.is_complete());
            }
            let retired = session.retire(&mut ended, cleanup);
            if let Disposition::Replacing(purpose) = session.disposition() {
                let Ok(images) = retired else { break };
                let Some(next) =
                    self.replace(session, supervisor, controls, outputs, purpose, images)
                else {
                    break;
                };
                ended = next;
                opening = Opening::Ready;
                continue;
            }
            let retry = match opening {
                Opening::Deferred(error) => {
                    // Report both even if a separate cleanup made the outputs safe.
                    fail(session, ErrorType::Acquisition, error);
                    break;
                }
                Opening::StoppedMissing(message) => {
                    session.announce(EventBody::Notice(Notice { message }));
                    break;
                }
                Opening::Cancelled | Opening::Failed => break,
                Opening::Retry(reason) => Some(reason),
                Opening::Ready => None,
            };
            if session.disposition() == Disposition::Recovering {
                self.tuning.lost(
                    retry
                        .as_deref()
                        .unwrap_or("The camera acquisition was interrupted."),
                );
            }
            let returned = match retired {
                Ok(images) if continuing(session, controls, &mut self.tuning) => images,
                _ => {
                    // There will be no retry event to carry the open error.
                    if let Some(message) = retry {
                        session.announce(EventBody::Notice(Notice { message }));
                    }
                    break;
                }
            };
            let Some(images) = returned.or(pool.take()) else {
                fail(
                    session,
                    ErrorType::Hardware,
                    "The image pool was not returned.",
                );
                break;
            };
            let Some(fault) =
                schedule.wait(&self.budget, session, controls, &mut self.tuning, retry)
            else {
                break;
            };
            if let Err(error) = supervisor.recheck() {
                fail(session, ErrorType::Hardware, error);
                break;
            }
            if !continuing(session, controls, &mut self.tuning) {
                break;
            }
            let mut process = match supervisor.start() {
                Ok(process) => process,
                Err(error) => {
                    session.sink_mut().launch_failed(&error);
                    fail(session, ErrorType::Hardware, error);
                    break;
                }
            };
            let request = OpenRequest::from(self.loaded.session.settings());
            *outputs = Outputs::Unknown;
            if !continuing(session, controls, &mut self.tuning) {
                opening = Opening::Cancelled;
                ended = session.close_before_open(process);
                continue;
            }
            if !self.budget.start(fault, now()) || session.opening(&process).is_err() {
                ended = session.close_before_open(process);
                opening = if session.disposition() == Disposition::Recovering {
                    Opening::Deferred(EXHAUSTED.to_owned())
                } else {
                    Opening::Failed
                };
                continue;
            }
            if let Err(error) = process.open(request) {
                opening = Opening::Failed;
                session.sink_mut().opening_failed();
                fail(session, ErrorType::Hardware, error);
                ended = Ended {
                    process: process.finish(),
                };
                continue;
            }
            let opened = match wait_for_open(session, controls, &mut self.tuning, &mut process) {
                Err(reason) => {
                    ended = Ended {
                        process: process.abort(),
                    };
                    opening = interrupted(reason, &ended.process.events, |error| {
                        fail(session, ErrorType::Hardware, error)
                    });
                    continue;
                }
                Ok(reply) => reply,
            };
            opening = match opened {
                Err(error) => {
                    let failure = classify_open_error(&error, |error| {
                        fail(session, ErrorType::Hardware, error)
                    });
                    if matches!(failure, Opening::Retry(_)) {
                        pool = Some(images);
                    }
                    failure
                }
                Ok(opened) => self.prepare(session, controls, &mut process, opened, images),
            };
            if !matches!(opening, Opening::Ready) {
                if !matches!(opening, Opening::Cancelled) {
                    session.sink_mut().opening_failed();
                }
                ended = Ended {
                    process: process.finish(),
                };
                continue;
            }
            ended = self.tuning.capture(session, process, controls);
        }
    }

    fn return_from_preview(
        &mut self,
        session: &mut Recording<'_, '_>,
        controls: &Controls<'_>,
        opened: &Opened,
        applied: &cam_recorder_config::AppliedSession,
        retired: ImagePool,
    ) -> Result<ImagePool, Opening> {
        let began = Instant::now();
        while !session.sink_mut().live.withdrawn() {
            if !continuing(session, controls, &mut self.tuning) {
                return Err(Opening::Cancelled);
            }
            if began.elapsed() > Duration::from_secs(2) {
                fail(
                    session,
                    ErrorType::Resources,
                    "Live did not return the sensor preview pool.",
                );
                return Err(Opening::Failed);
            }
            thread::sleep(TURN);
        }
        let player = session.sink_mut().live.player_running();
        if let Err(reason) =
            self.tuning
                .begin_return(&self.loaded.session, applied, opened, retired, player)
        {
            fail(session, ErrorType::Resources, reason);
            return Err(Opening::Failed);
        }
        loop {
            if !continuing(session, controls, &mut self.tuning) {
                return Err(Opening::Cancelled);
            }
            match self.tuning.poll_return() {
                Some(Ok(images)) => return Ok(images),
                Some(Err(reason)) => {
                    fail(session, ErrorType::Resources, reason);
                    return Err(Opening::Failed);
                }
                None => thread::sleep(TURN),
            }
        }
    }

    fn prepare(
        &mut self,
        session: &mut Recording<'_, '_>,
        controls: &Controls<'_>,
        process: &mut CameraProcess<'_>,
        opened: Opened,
        images: ImagePool,
    ) -> Opening {
        // Drain writer answers before taking the capacity snapshot. No other
        // service turn may release a slot before this startup is logged.
        if !continuing(session, controls, &mut self.tuning) {
            return Opening::Cancelled;
        }
        let preview = session.previewing();
        let verified = if preview {
            startup::checked_readback(&self.loaded.session, &opened)
        } else {
            startup::read_back(&self.loaded, &opened, &images)
        };
        let applied = match verified {
            Ok(applied) => applied,
            Err(error) => {
                fail(session, ErrorType::Hardware, error.reason);
                return Opening::Failed;
            }
        };
        let images = if preview {
            if let Err(error) = session.check_tuning_identity(process) {
                fail(session, ErrorType::Hardware, error);
                return Opening::Failed;
            }
            if let Err(error) = self
                .facts
                .replacement(&applied, &opened, session.capacity())
            {
                fail(session, ErrorType::Hardware, error.reason);
                return Opening::Failed;
            }
            match self.return_from_preview(session, controls, &opened, &applied, images) {
                Ok(images) => images,
                Err(reason) => return reason,
            }
        } else {
            images
        };
        // Servicing the allocator can change capacity. Refresh startup
        // evidence after the last service turn.
        let (route, events) = match self
            .facts
            .replacement(&applied, &opened, session.capacity())
        {
            Ok(result) => result,
            Err(error) => {
                fail(session, ErrorType::Hardware, error.reason);
                return Opening::Failed;
            }
        };
        let trial = readback::trial(&opened.applied, &opened.cameras, opened.board_hz);
        if !self.tuning.recovered(&trial) {
            fail(
                session,
                ErrorType::Hardware,
                "The cameras did not confirm the current settings after recovery.",
            );
            return Opening::Failed;
        }
        let restarted = if preview {
            session.sink_mut().live.prepare_return(&applied);
            session.restart_after_preview(&opened, process, &route, &images)
        } else {
            session.restart(&opened, process, &route)
        };
        if restarted.is_err() {
            return Opening::Failed;
        }
        for event in events {
            session.announce(event);
        }
        for message in opened.warnings {
            session.announce(EventBody::Notice(Notice { message }));
        }
        if !continuing(session, controls, &mut self.tuning) {
            return Opening::Cancelled;
        }
        if let Err(error) = process.hand_over(images) {
            fail(session, ErrorType::Hardware, error);
            return Opening::Failed;
        }
        Opening::Ready
    }
}

#[derive(Default)]
struct Schedule {
    episode: Option<u64>,
    attempts: u32,
}

impl Schedule {
    fn wait(
        &mut self,
        budget: &RecoveryBudget,
        session: &mut Recording<'_, '_>,
        controls: &Controls<'_>,
        tuning: &mut Controller,
        retry: Option<String>,
    ) -> Option<u64> {
        let Some(fault) = session.recovery_since().map(|time| time.0) else {
            fail(
                session,
                ErrorType::Acquisition,
                "The recovery has no start time.",
            );
            return None;
        };
        if self.episode != Some(fault) {
            self.episode = Some(fault);
            self.attempts = 0;
        }
        let at = now();
        let Some(next) = budget.next(fault, at) else {
            if let Some(reason) = retry {
                session.retry(reason);
            }
            fail(session, ErrorType::Acquisition, EXHAUSTED);
            return None;
        };
        self.attempts += 1;
        let wait = Duration::from_nanos(next - at);
        let progress = format!(
            "Recovery open {} of 5 in {:.1} s.",
            self.attempts,
            wait.as_secs_f64()
        );
        if let Some(reason) = retry {
            session.retry(format!("{reason}. {progress}"));
        } else {
            session.announce(EventBody::Notice(Notice { message: progress }));
        }
        while continuing(session, controls, tuning) {
            let left = next.saturating_sub(now());
            if left == 0 {
                return Some(fault);
            }
            thread::sleep(TURN.min(Duration::from_nanos(left)));
        }
        None
    }
}

/// A stop during an unanswered open aborts the process. The caller still
/// settles the supervisor and checks the cleanup against that launch.
fn wait_for_open(
    session: &mut Recording<'_, '_>,
    controls: &Controls<'_>,
    tuning: &mut Controller,
    process: &mut CameraProcess<'_>,
) -> Result<Result<Opened, CameraError>, Opening> {
    while continuing(session, controls, tuning) {
        match process.next(Instant::now() + TURN) {
            Ok(Some(Event::Opened(reply))) => return Ok(reply),
            Ok(_) => {}
            Err(error) => {
                fail(session, ErrorType::Hardware, error);
                return Err(Opening::Failed);
            }
        }
    }
    Err(Opening::Cancelled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unexpected(error: &CameraError) {
        panic!("unexpected hardware failure: {error}");
    }

    #[test]
    fn cancellation_keeps_a_queued_open_failure_until_release_is_checked() {
        // The supervisor returned this reply from abort, never from next.
        let drained = [
            Event::Input(Vec::new()),
            Event::Opened(Err(CameraError::failed("open failed after use"))),
        ];
        let result = interrupted(Opening::Cancelled, &drained, unexpected);
        // Only Ready can start pulses. Deferred stops after retirement, so
        // a failed release has priority over the acquisition error.
        assert!(matches!(result, Opening::Deferred(message) if message == "open failed after use"));
    }

    #[test]
    fn a_missing_camera_after_cancellation_is_a_notice_instead_of_a_retry() {
        let missing = CameraError::CamerasMissing {
            missing: vec!["synthetic".into()],
        };
        let reason = missing.to_string();
        assert!(matches!(
            classify_open_error(&missing, unexpected),
            Opening::Retry(_)
        ));
        let drained = [Event::Opened(Err(missing))];
        let result = interrupted(Opening::Cancelled, &drained, unexpected);
        assert!(matches!(result, Opening::StoppedMissing(message) if message == reason));
    }

    #[test]
    fn cancellation_reports_a_hardware_error_only_when_one_arrived() {
        let cancelled = interrupted(Opening::Cancelled, &[], unexpected);
        assert!(matches!(cancelled, Opening::Cancelled));

        let error = CameraError::SettingDiffers {
            camera: None,
            setting: "mode".into(),
            requested: "a".into(),
            actual: "b".into(),
        };
        let expected = error.to_string();
        let drained = [Event::Opened(Err(error))];
        let mut failure = None;
        let result = interrupted(Opening::Cancelled, &drained, |error| {
            failure = Some(error.to_string());
        });
        assert!(matches!(result, Opening::Failed));
        assert_eq!(failure, Some(expected));
    }
}
