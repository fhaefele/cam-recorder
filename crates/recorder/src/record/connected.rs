//! The command owns the board lock, terminal and log around a recording session.

use super::{
    budget::RecoveryBudget,
    log::Log,
    preflight::ActivePool,
    readback,
    recovery::Recovery,
    startup::{self, Space},
    tuning::Controller,
};
use crate::{
    ConnectedCameras, Controls, FinishedSession, RecordError, RecordProblem,
    cameras::ENDING_SEARCH,
    check::compare_for_record,
    hardware::{problem, unknown_outputs},
};
use cam_recorder_camera_protocol::{ExitReason, Inventory, OpenRequest, Opened};
use cam_recorder_camera_supervisor::{CameraProcess, End, Event, Exit, Outputs, Supervisor};
use cam_recorder_config::{KeyboardBinding, LoadedSession, RequestedSession};
use cam_recorder_events::{
    CleanupFailure, CleanupStage, ErrorType, EventBody, RecordStatus, SessionStart, error_text,
};
use cam_recorder_images::PageResidence;
use cam_recorder_output::RunDirectory;
use cam_recorder_preview::Services;
use cam_recorder_requests::{Input, Keyboard, MonotonicNanos, Step, StopCause};
use cam_recorder_session::{Outcome, Plan, Report, Session};
use cam_recorder_tuning_web::Routes;
use std::{
    io,
    sync::{Arc, OnceLock},
    time::{Duration, Instant, SystemTime},
};

pub(super) type Result<T> = std::result::Result<T, RecordError>;

pub(super) fn hardware(reason: impl ToString) -> RecordError {
    RecordError::new(RecordProblem::Hardware, reason.to_string())
}

pub(super) fn resources(reason: impl ToString) -> RecordError {
    RecordError::new(RecordProblem::Resources, reason.to_string())
}

impl Controls<'_> {
    fn interrupted(&self) -> RecordError {
        match self.inputs.try_recv() {
            Ok(Input::Failed(error)) => RecordError::new(RecordProblem::Other, error_text(&error)),
            _ => RecordError::new(RecordProblem::Interrupted, ""),
        }
    }

    fn check(&self) -> Result<()> {
        if self.signals.is_stopping() {
            return Err(self.interrupted());
        }
        Ok(())
    }

    fn keyboard(&self, binding: KeyboardBinding) -> io::Result<Keyboard> {
        let signals = self.signals.clone();
        let step = Step::start("open-keyboard", move || {
            Keyboard::open(io::stdin(), &binding, &signals)
        })?;
        match step.unless_stopped(self.signals) {
            Ok(result) => result.map_err(io::Error::other),
            Err(step) => {
                drop(step.within(Duration::from_secs(1)));
                Err(io::Error::from(io::ErrorKind::Interrupted))
            }
        }
    }

    fn wait<T: Send + 'static>(&self, work: Step<Result<T>>) -> Result<T> {
        let result = work
            .unless_stopped(self.signals)
            .map_err(|_| self.interrupted())?;
        self.check()?;
        result
    }

    fn step<T: Send + 'static>(
        &self,
        name: &str,
        work: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.check()?;
        self.wait(Step::start(name, work).map_err(resources)?)
    }
}

struct Preflight {
    space: Space,
    inventory: Inventory,
}

/// Keep the same board locked from discovery to the end of capture.
fn search(
    cameras: ConnectedCameras,
    loaded: &LoadedSession,
    controls: &Controls<'_>,
    status: &mut RecordStatus,
) -> Result<(Supervisor, Preflight)> {
    let verbose = status.is_verbose();
    let search = Step::start("camera-search", move || {
        let mut supervisor = cameras.supervisor().map_err(|reason| {
            RecordError::new(
                RecordProblem::Discovery,
                format!("{reason}; {}", unknown_outputs()),
            )
        })?;
        let mut output = String::new();
        let searched = ConnectedCameras::discover(&mut supervisor, &mut output, verbose);
        Ok((supervisor, searched, output))
    })
    .map_err(resources)?;
    let result: Result<_> = match search.unless_stopped(controls.signals) {
        Ok(result) => result,
        Err(search) => {
            status.warning(ENDING_SEARCH);
            // Give a search that has the board time to release it.
            search
                .within(Duration::from_secs(2))
                .ok_or_else(|| RecordError::new(RecordProblem::Interrupted, unknown_outputs()))?
        }
    };
    let (supervisor, searched, output) = result?;
    status.camera_output(
        &output,
        searched.found.is_err() || searched.outputs.is_some(),
    );
    // A stop can arrive while a failed search is releasing the board.
    // Keep that result even when a separate cleanup made the outputs safe.
    let found = searched.found.map_err(RecordError::from);
    if let Some(reason) = searched.outputs {
        let mut error = found.err().unwrap_or_else(|| hardware(""));
        error.reason = [error.reason, reason]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("; ");
        return Err(error);
    }
    let inventory = found?;
    controls.check()?;
    let findings = compare_for_record(loaded.session.settings(), &inventory, |note| {
        status.warning(note);
    });
    let loaded = loaded.clone();
    let space = controls.step("check-output", move || Space::check(&loaded, findings))?;
    Ok((supervisor, Preflight { space, inventory }))
}

pub(crate) fn record(
    cameras: &ConnectedCameras,
    loaded: LoadedSession,
    controls: Controls<'_>,
    status: &mut RecordStatus,
) -> Result<FinishedSession> {
    let (mut supervisor, preflight) = search(cameras.clone(), &loaded, &controls, status)?;
    let directory = loaded.session.directory().to_owned();
    let (run, file) = controls.step("new-run", move || {
        let mut run = RunDirectory::create(&directory, SystemTime::now()).map_err(resources)?;
        let file = run.create_log().map_err(resources)?;
        Ok((run, file))
    })?;
    let mut log = Log::start(file, status)?;
    log.emit(EventBody::SessionStart(SessionStart {
        configuration_path: loaded.path.display().to_string(),
        run_directory: run.path().display().to_string(),
    }));
    log.emit(preflight.space.event());
    if let Some(warning) = &preflight.space.player_warning {
        log.notice(warning);
    }
    // Retain the last evidence across an unwind, even after capture and before
    // the session has produced its summary.
    let mut outputs = Outputs::Untouched;
    let capture = || {
        capture(
            &mut supervisor,
            loaded,
            preflight,
            run,
            &controls,
            &mut log,
            &mut outputs,
        )
    };
    let result = super::contained(capture);
    let (run, mut finished) = match result {
        Err(mut error) => {
            let mut warning = None;
            if let Some(end) = supervisor.settle() {
                log.cleanup_output(&end.output, true);
                warning = problem(end);
                if let Some(reason) = &end.exit_error {
                    startup_hardware_failure(&mut error, reason);
                }
                if let Some(EventBody::CleanupFailure(failure)) = end
                    .report
                    .as_ref()
                    .ok()
                    .and_then(super::log::release_failure)
                {
                    let reason = format!(
                        "could not release the board during cleanup: {}",
                        failure.message
                    );
                    startup_hardware_failure(&mut error, &reason);
                    log.emit(EventBody::CleanupFailure(failure));
                }
                outputs = if end.outputs_are_safe() {
                    Outputs::Safe
                } else {
                    Outputs::Unknown
                };
            }
            if outputs == Outputs::Unknown {
                let message = warning.unwrap_or_else(unknown_outputs);
                startup_hardware_failure(&mut error, &message);
                log.emit(unsafe_outputs(message));
            }
            log.failed(&error);
            (None, Err(error))
        }
        Ok(report) => {
            let finished = outcome(report.outcome, &mut log, &controls, report.run.as_ref());
            (report.run, finished)
        }
    };
    // Keep serving Live until the disk has confirmed the session files.
    log.live
        .retiring(cam_recorder_session::Disposition::Stopping);
    let live = std::mem::replace(&mut log.live, super::live::Live::new());
    match log.close(run, outputs) {
        Ok(true) => {
            if let Ok(session) = &mut finished {
                session.run_directory = None;
            }
        }
        Ok(false) => {}
        Err(error) => match &mut finished {
            Ok(_) => finished = Err(error),
            Err(first) => first.reason.push_str(&format!("; {}", error.reason)),
        },
    }
    if let Some(failure) = live.stop(status, &finished) {
        // The last log event must remain shutdown-complete.
        status.warning(&failure.message);
    }
    finished
}

/// Keep the reason for stopping, but a failed hardware operation is no
/// longer a routine cancellation.
fn startup_hardware_failure(error: &mut RecordError, reason: &str) {
    if error.problem == RecordProblem::Interrupted {
        error.reason = cam_recorder_events::Failure::from(error.clone()).to_string();
        error.problem = RecordProblem::Hardware;
    }
    if error.reason.is_empty() {
        error.reason.push_str(reason);
    } else {
        error.reason = format!("{reason}; {}", error.reason);
    }
}

fn interrupted_end(error: &mut RecordError, end: &End, aborted: bool) {
    if error.problem != RecordProblem::Interrupted {
        return;
    }
    // A stop can win the race with a reply that was already in the socket.
    for event in &end.events {
        if let Event::Opened(Err(reason)) = event {
            startup_hardware_failure(error, &reason.to_string());
        }
    }
    if let Some(EventBody::CleanupFailure(failure)) =
        end.release.as_ref().and_then(super::log::close_failure)
    {
        startup_hardware_failure(error, &failure.message);
    }
    // The abort drain does not report EOF as a failure. Any failure
    // recorded here preceded the deliberate kill.
    if let Some(failure) = &end.failure {
        startup_hardware_failure(error, &failure.to_string());
    }
    let killed = aborted && end.exit == Exit::Signal(rustix::process::Signal::KILL.as_raw());
    if !killed && end.exit != Exit::Reason(ExitReason::Finished) {
        startup_hardware_failure(error, &end.exit.to_string());
    }
}

#[test]
fn interrupting_startup_keeps_a_queued_open_error_or_failed_close() {
    use cam_recorder_camera_protocol::{CameraError, ReleaseReport};
    let cancellation = || RecordError::new(RecordProblem::Interrupted, "");
    let mut end = End {
        launch: Default::default(),
        failure: None,
        exit: Exit::Signal(rustix::process::Signal::KILL.as_raw()),
        outputs: Outputs::Unknown,
        release: None,
        events: Vec::new(),
        pool: None,
        output: Default::default(),
    };
    let mut error = cancellation();
    interrupted_end(&mut error, &end, true);
    assert_eq!(error.problem, RecordProblem::Interrupted);
    end.events
        .push(Event::Opened(Err(CameraError::failed("open failed"))));
    interrupted_end(&mut error, &end, true);
    assert_eq!(error.problem, RecordProblem::Hardware);
    assert!(error.reason.contains("open failed"));

    let mut error = cancellation();
    end.events.clear();
    end.failure = Some(cam_recorder_camera_supervisor::Failure::Ended);
    interrupted_end(&mut error, &end, true);
    assert_eq!(error.problem, RecordProblem::Hardware);

    let mut error = cancellation();
    end.failure = Some(cam_recorder_camera_supervisor::Failure::WrongMessage(
        "contradictory opening".into(),
    ));
    interrupted_end(&mut error, &end, true);
    assert_eq!(error.problem, RecordProblem::Hardware);
    assert!(error.reason.contains("contradictory opening"));

    let mut error = cancellation();
    end.failure = None;
    end.exit = Exit::Reason(ExitReason::Finished);
    end.outputs = Outputs::Safe;
    end.release = Some(ReleaseReport {
        triggers_stopped: Ok(()),
        acknowledgement_low: Ok(()),
        released: Err(CameraError::failed("still held")),
    });
    interrupted_end(&mut error, &end, false);
    assert_eq!(error.problem, RecordProblem::Hardware);
    assert!(error.reason.contains("still held"));
}

#[test]
fn the_recorder_names_a_panic_only_once() {
    let error = super::contained::<(), RecordError>(|| panic!("synthetic")).unwrap_err();
    let failure = cam_recorder_events::Failure::from(error);
    assert_eq!(
        failure.to_string(),
        "Recording failed: internal error: synthetic"
    );
}

pub(super) fn unsafe_outputs(message: String) -> EventBody {
    EventBody::CleanupFailure(CleanupFailure {
        stage: CleanupStage::HardwareClose,
        error_type: ErrorType::Hardware,
        message,
    })
}

fn outcome(
    outcome: Outcome,
    log: &mut Log<'_>,
    controls: &Controls<'_>,
    run: Option<&RunDirectory>,
) -> Result<FinishedSession> {
    let Some(problem) = outcome.problem else {
        if !log.armed && controls.signals.is_stopping() {
            return Err(controls.interrupted());
        }
        let run = run.ok_or_else(|| {
            resources("the disk did not return the run directory for verification")
        })?;
        return Ok(FinishedSession {
            run_directory: Some(run.path().display().to_string()),
            recordings: outcome.recordings,
        });
    };

    let kind = match problem.kind {
        ErrorType::Acquisition => RecordProblem::Acquisition,
        ErrorType::Publication => RecordProblem::Publication,
        ErrorType::Hardware if log.armed => RecordProblem::HardwareFault,
        ErrorType::Hardware => RecordProblem::Hardware,
        ErrorType::Configuration => RecordProblem::Configuration,
        ErrorType::Resources => RecordProblem::Resources,
        _ => RecordProblem::Other,
    };
    let mut reason = problem.message;
    for path in outcome.unfinished {
        if !reason.contains(&path) {
            sentence(&mut reason, &format!("Unfinished recording: {path}"));
        }
    }
    Err(RecordError::new(kind, reason))
}

fn sentence(text: &mut String, next: &str) {
    if !text.ends_with(['.', '?', '!']) {
        text.push('.');
    }
    text.push(' ');
    text.push_str(next);
}

fn capture(
    supervisor: &mut Supervisor,
    loaded: LoadedSession,
    preflight: Preflight,
    run: RunDirectory,
    controls: &Controls<'_>,
    log: &mut Log<'_>,
    outputs: &mut Outputs,
) -> Result<Report> {
    controls.check()?;
    let mut process = supervisor
        .start()
        .inspect_err(|error| log.launch_failed(error))
        .map_err(hardware)?;
    controls.check()?;
    let request = OpenRequest::from(loaded.session.settings());
    let budget = RecoveryBudget::new(MonotonicNanos::now().0);
    process.open(request).map_err(hardware)?;
    *outputs = Outputs::Unknown;
    let Preflight {
        mut space,
        inventory,
    } = preflight;
    let player_enabled = space.player_enabled();
    let preview_warning = space.preview_warning.take();
    let requested = loaded.clone();
    let pool = Step::start("image-pool", move || space.allocate(&requested)).map_err(resources)?;
    let verified = match wait_for_cameras(&mut process, controls, &loaded.session, &inventory) {
        Ok(verified) => verified,
        Err(mut error) => {
            // Abort an unanswered open without waiting for its full driver timeout.
            let end = if error.problem == RecordProblem::Interrupted {
                let end = process.abort();
                interrupted_end(&mut error, &end, true);
                end
            } else {
                log.opening_failed();
                process.finish()
            };
            *outputs = end.outputs;
            if error.problem == RecordProblem::Interrupted {
                log.status.camera_output(&end.output.text, false);
            } else {
                log.end(&end, true);
            }
            return Err(error);
        }
    };
    let ready = prepare(
        &mut process,
        loaded.clone(),
        run,
        verified.opened,
        pool,
        controls,
        log,
    );
    let Ready {
        run,
        plan,
        mut events,
        binding,
        facts,
        settings,
        pool,
    } = match ready {
        Ok(ready) => ready,
        Err(mut error) => {
            if error.problem != RecordProblem::Interrupted {
                log.opening_failed();
            }
            let end = process.finish();
            *outputs = end.outputs;
            interrupted_end(&mut error, &end, false);
            log.end(&end, error.problem != RecordProblem::Interrupted);
            return Err(error);
        }
    };
    // Give the recording workers first claim on the available threads.
    let directory = run.path().to_owned();
    let run_id = plan.run_id;
    let mut session = Session::new(plan, run, &process, &mut *log).map_err(hardware)?;
    session.enable_recovery();
    // A failed or timed-out server must never own tuning workers or gate
    // recording. Publish the routes only after startup, before announcing Live.
    let routes = Arc::new(OnceLock::<Option<Routes>>::new());
    let handler = routes.clone();
    let presentation = routes.clone();
    let live = session.sink_mut().live.start(
        settings,
        &directory,
        preview_warning,
        player_enabled,
        &mut events,
        Services::default()
            .settings(move |request| Routes::answer_during_startup(&handler, request))
            .presentation(move |client, run, lease, epoch| {
                presentation
                    .get()
                    .and_then(Option::as_ref)
                    .is_some_and(|routes| routes.may_edit(client, run, lease, epoch))
            }),
    );
    let mut tuning = if live
        && let Some((controller, connected)) = Controller::connect(
            &mut session,
            run_id,
            &loaded,
            &verified.trial,
            verified.limits,
            pool,
            &mut events,
        ) {
        let _ = routes.set(Some(connected));
        controller
    } else {
        // The controller will never be installed. An unavailable or stale
        // lease during a running session must never take this path.
        session.sink_mut().live.without_controller();
        let _ = routes.set(None);
        Controller::default()
    };
    for event in events {
        session.announce(event);
    }
    let keyboard = match binding.map(|key| controls.keyboard(key)).transpose() {
        Ok(keyboard) => keyboard,
        // The stop is still in the channel for Session::capture.
        Err(_) if controls.signals.is_stopping() => None,
        Err(error) => {
            // The session has open cameras, so close them through the ordinary
            // shutdown path. A closed gate prevents even the first pulse.
            session.fail(cam_recorder_session::Problem {
                kind: ErrorType::Configuration,
                message: error_text(&error),
            });
            None
        }
    };
    let ended = tuning.capture(&mut session, process, controls);
    let mut recovery = Recovery {
        budget,
        tuning,
        loaded,
        facts,
    };
    recovery.run(&mut session, supervisor, controls, outputs, ended);
    recovery.tuning.stop(&mut session);
    let mut wait = Saving::default();
    let mut report = session.finish_retired_until(|log, count| wait.give_up(log, count, controls));
    // Keyboard also restores the terminal on unwind, with the same time limit.
    if let Some(keyboard) = keyboard
        && let Err(error) = keyboard.close()
    {
        log.emit(EventBody::CleanupFailure(CleanupFailure {
            stage: CleanupStage::TerminalRestore,
            error_type: ErrorType::Io,
            message: error_text(&error),
        }));
    }
    for notice in report.outcome.notices.drain(..) {
        log.notice(notice);
    }
    Ok(report)
}

/// Only a deliberate confirmation while saving can abandon an accepted recording.
#[derive(Default)]
struct Saving {
    began: Option<MonotonicNanos>,
    answered: Arc<OnceLock<MonotonicNanos>>,
    previous: Option<MonotonicNanos>,
}

impl Saving {
    fn give_up(&mut self, log: &mut Log<'_>, count: usize, controls: &Controls<'_>) -> bool {
        if count == 0 {
            return false;
        }
        let plural = if count == 1 { "" } else { "s" };
        let began = *self.began.get_or_insert_with(|| {
            log.notice(format!("Saving {count} recording{plural}."));
            MonotonicNanos::now()
        });
        for input in controls.inputs.try_iter() {
            let Input::Stop(stop) = input else { continue };
            if stop.cause != StopCause::CtrlC || stop.detected <= began {
                continue;
            }
            if self.previous.is_none() {
                let answered = Arc::clone(&self.answered);
                log.status.on_next_notice_written(move || {
                    let _ = answered.set(MonotonicNanos::now());
                });
                log.notice(format!("Still saving {count} recording{plural}. Wait at least one second and press Ctrl+C again to give up."));
            }
            if self.confirmed(stop.detected) {
                return true;
            }
        }
        false
    }

    fn confirmed(&mut self, detected: MonotonicNanos) -> bool {
        let previous = self.previous.replace(detected);
        self.answered.get().is_some_and(|answer| detected > *answer)
            && previous.is_some_and(|last| detected.0.saturating_sub(last.0) >= 1_000_000_000)
    }
}

struct Ready {
    run: RunDirectory,
    plan: Plan,
    events: Vec<EventBody>,
    binding: Option<KeyboardBinding>,
    facts: startup::Facts,
    settings: cam_recorder_config::Settings,
    pool: ActivePool,
}

fn prepare(
    process: &mut CameraProcess<'_>,
    loaded: LoadedSession,
    run: RunDirectory,
    opened: Opened,
    pool: Step<Result<cam_recorder_images::ImagePool>>,
    controls: &Controls<'_>,
    log: &mut Log<'_>,
) -> Result<Ready> {
    let pool = controls.wait(pool)?;
    let applied = startup::read_back(&loaded, &opened, &pool)?;
    let settings = applied.settings().clone();
    let recording = &settings.recording;
    let binding = recording
        .keyboard_enabled
        .then(|| recording.keyboard_binding.clone());
    if pool.page_residence() == PageResidence::Present {
        log.notice("Image memory could not be locked. Check the locked memory limit (ulimit -l).");
    }
    for warning in &opened.warnings {
        log.notice(warning);
    }
    let active_pool = ActivePool::from(&pool);
    process.hand_over(pool).map_err(hardware)?;
    let startup::Saved {
        run,
        plan,
        events,
        facts,
    } = controls.step("save-settings", move || {
        startup::save(run, loaded, opened, applied)
    })?;
    Ok(Ready {
        pool: active_pool,
        run,
        plan,
        events,
        binding,
        facts,
        settings,
    })
}

fn wait_for_cameras(
    process: &mut CameraProcess<'_>,
    controls: &Controls<'_>,
    requested: &RequestedSession,
    inventory: &Inventory,
) -> Result<readback::Verified> {
    loop {
        controls.check()?;
        let until = Instant::now() + Duration::from_millis(10);
        if let Some(Event::Opened(opened)) = process.next(until).map_err(hardware)? {
            let opened = opened.map_err(|error| {
                let mut reason = error.to_string();
                if let Some(refusal) = process.refusal()
                    && let Some(rate) = readback::lower_rate(requested, inventory, refusal)
                {
                    reason.push_str(&format!(". Try {rate} Hz for the whole group"));
                }
                hardware(reason)
            })?;
            return readback::verify(requested, inventory, opened);
        }
    }
}

#[test]
fn confirmation_requires_an_answer_and_a_quiet_second_since_the_last_press() {
    let mut wait = Saving::default();
    let press = |ms: u64| MonotonicNanos(ms * 1_000_000u64);
    assert!(!wait.confirmed(press(0)));
    wait.answered.set(press(1500)).unwrap();
    assert!(!wait.confirmed(press(1400)));
    assert!(!wait.confirmed(press(1600)));
    assert!(!wait.confirmed(press(2599)));
    assert!(wait.confirmed(press(3599)));
}
