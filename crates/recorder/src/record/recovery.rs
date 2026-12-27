//! Replace an acquisition without replacing the session, its writers or its image pool.

use super::{budget::RecoveryBudget, connected::unsafe_outputs, log::Log, startup};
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
fn continuing(session: &mut Recording<'_, '_>, controls: &Controls<'_>) -> bool {
    let began = Instant::now();
    loop {
        if session.service(&controls.inputs) != Disposition::Recovering {
            return false;
        }
        if !controls.signals.is_stopping() {
            return true;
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
        let mut retry = None;
        let mut failed_open = None;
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
            // The camera program can exit cleanly after reporting an open error.
            let open_error = retry.is_some() || failed_open.is_some();
            session.sink_mut().end(&ended.process, open_error);
            if let Some(end) = cleanup {
                session
                    .sink_mut()
                    .status
                    .camera_output(&end.output.text, !end.is_complete());
            }
            let retired = session.retire(&mut ended, cleanup);
            // A failed release takes precedence over an ordinary open error.
            // Report both even if a separate cleanup made the outputs safe.
            if let Some(error) = failed_open.take() {
                fail(session, ErrorType::Acquisition, error);
                break;
            }
            let Ok(returned) = retired else {
                break;
            };
            if !continuing(session, controls) {
                break;
            }
            let Some(images) = returned.or(pool.take()) else {
                fail(
                    session,
                    ErrorType::Hardware,
                    "The image pool was not returned.",
                );
                break;
            };
            let Some(fault) = schedule.wait(&self.budget, session, controls, retry.take()) else {
                break;
            };
            if let Err(error) = supervisor.recheck() {
                fail(session, ErrorType::Hardware, error);
                break;
            }
            if !continuing(session, controls) {
                break;
            }
            let mut process = match supervisor.start() {
                Ok(process) => process,
                Err(error) => {
                    fail(session, ErrorType::Hardware, error);
                    break;
                }
            };
            let request = OpenRequest::from(self.loaded.session.settings());
            *outputs = Outputs::Unknown;
            if !continuing(session, controls)
                || !self.budget.start(fault, now())
                || session.opening(&process).is_err()
            {
                ended = session.close_before_open(process);
                // Even when the budget expired, settle this process before
                // reporting an ordinary acquisition failure.
                if session.disposition() == Disposition::Recovering {
                    failed_open = Some(EXHAUSTED.to_owned());
                }
                continue;
            }
            if let Err(error) = process.open(request) {
                fail(session, ErrorType::Hardware, error);
                ended = Ended {
                    process: process.finish(),
                };
                continue;
            }
            let opened = match wait_for_open(session, controls, &mut process) {
                None => {
                    ended = Ended {
                        process: process.abort(),
                    };
                    continue;
                }
                Some(Err(error)) => {
                    if matches!(error, CameraError::CamerasMissing { .. }) {
                        retry = Some(error.to_string());
                        pool = Some(images);
                    } else if matches!(error, CameraError::Failed(_)) {
                        failed_open = Some(error.to_string());
                    } else {
                        fail(session, ErrorType::Hardware, error);
                    }
                    ended = Ended {
                        process: process.finish(),
                    };
                    continue;
                }
                Some(Ok(opened)) => opened,
            };
            if !self.prepare(session, controls, &mut process, opened, images) {
                ended = Ended {
                    process: process.finish(),
                };
                continue;
            }
            ended = session.capture_with_signals(process, &controls.inputs, controls.signals);
        }
    }

    fn prepare(
        &self,
        session: &mut Recording<'_, '_>,
        controls: &Controls<'_>,
        process: &mut CameraProcess<'_>,
        opened: Opened,
        images: ImagePool,
    ) -> bool {
        // Drain writer answers before taking the capacity snapshot. No other
        // service turn may release a slot before this startup is logged.
        if !continuing(session, controls) {
            return false;
        }
        let verified = startup::read_back(&self.loaded, &opened, &images).and_then(|applied| {
            self.facts
                .replacement(&applied, &opened, session.capacity())
        });
        let (route, events) = match verified {
            Ok(result) => result,
            Err(error) => {
                fail(session, ErrorType::Hardware, error.reason);
                return false;
            }
        };
        if session.restart(&opened, process, &route).is_err() {
            return false;
        }
        for event in events {
            session.announce(event);
        }
        for message in opened.warnings {
            session.announce(EventBody::Notice(Notice { message }));
        }
        if !continuing(session, controls) {
            return false;
        }
        if let Err(error) = process.hand_over(images) {
            fail(session, ErrorType::Hardware, error);
            return false;
        }
        true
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
        while continuing(session, controls) {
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
    process: &mut CameraProcess<'_>,
) -> Option<Result<Opened, CameraError>> {
    while continuing(session, controls) {
        match process.next(Instant::now() + TURN) {
            Ok(Some(Event::Opened(reply))) => return Some(reply),
            Ok(_) => {}
            Err(error) => {
                fail(session, ErrorType::Hardware, error);
                break;
            }
        }
    }
    None
}
