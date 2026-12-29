//! The record command with a fresh camera process after a capture fault.

use super::*;

impl Rig {
    fn damaged_image() -> Self {
        let mut rig = Self::recording();
        rig.script.incidents.push(Incident::CorruptImage {
            camera: CameraName::ALL[0],
            pulse: 80,
        });
        rig
    }

    pub(super) fn reopen(&mut self, script: Script) {
        self.script.later_opens.push(script.into_argument());
    }

    pub(super) fn check_greeting_diagnostics(&self) {
        let status = self.output("stdout");
        let errors = self.output("stderr");
        let log = fs::read_to_string(self.session.run_directory().join("runtime.jsonl")).unwrap();
        assert!(log.contains("camera program did not answer"), "{log}");
        assert!(!log.contains("before greeting"), "{log}");
        check_greeting_output(&status, &errors);
    }

    fn missing_camera(&mut self) {
        self.reopen(Script {
            absent: vec!["synthetic-1".into()],
            ..Script::default()
        });
    }

    // Allow time for one real 12 s interval between attempts at a time.
    pub(super) fn wait_for_event(&self, child: &mut Child, name: &str, count: usize) {
        let event = format!("\"event\":\"{name}\"");
        self.wait_for_log(child, &event, count, Duration::from_secs(30));
    }
}

pub(super) fn events<'a>(log: &'a [Value], name: &str) -> Vec<&'a Value> {
    log.iter().filter(|line| line["event"] == name).collect()
}

pub(super) fn check_run(log: &[Value]) {
    for name in ["session-start", "resource-preflight", "shutdown-complete"] {
        assert_eq!(events(log, name).len(), 1, "{name}");
    }
    assert!(events(log, "configuration-applied").is_empty());
    let startups = events(log, "startup");
    assert_eq!(startups.len(), 2);
    assert_eq!(startups[0]["acquisition_index"], 1);
    assert_eq!(startups[1]["acquisition_index"], 2);
    for field in [
        "run_id",
        "run_directory",
        "configuration_revision",
        "configuration_path",
        "effective_configuration_path",
        "requested_configuration_sha256",
        "configuration_sha256",
        "resolved_configuration",
    ] {
        assert!(!startups[0][field].is_null(), "{field}");
        assert_eq!(startups[0][field], startups[1][field], "{field}");
    }
    let settings = events(log, "hardware-configuration");
    assert_eq!(settings.len(), 2);
    assert_eq!(settings[0]["cameras"], settings[1]["cameras"]);
    let boundary = log
        .iter()
        .position(|line| line["event"] == "recovery-restarting")
        .unwrap();
    let (old, replacement) = log.split_at(boundary + 1);
    assert!(old.iter().all(|line| line["acquisition_index"] == 1));
    assert!(
        replacement
            .iter()
            .all(|line| line["acquisition_index"] == 2)
    );
    assert_eq!(log[boundary]["next_acquisition_index"], 2);
}

pub(super) fn live_with_fault(pulse: u64) -> Rig {
    let mut rig = live::configured("port = 0");
    rig.script.incidents.push(Incident::CorruptImage {
        camera: CameraName::ALL[0],
        pulse,
    });
    rig
}

#[test]
fn live_reports_the_failure_to_recover_and_its_cause() {
    let mut rig = live_with_fault(80);
    let cause = "could not reopen the camera";
    rig.reopen(Script {
        faults: vec![PlannedFault::new(Step::Open, Fault::Fail(cause.into()))],
        ..Script::default()
    });
    let child = rig.start();
    let mut page = live::watch(&rig);
    while page.state["is_over"] != true {
        page.ask();
    }
    let last = rig.finish(child, 1);
    assert_eq!(last["code"], "acquisition_failed");
    assert_eq!(one(&rig.log(), "recovery-failed")["message"], cause);
    let outcome = &page.state["outcome"];
    assert_eq!(outcome["title"], "Acquisition recovery failed");
    assert_eq!(outcome["cause"], cause);
}

#[test]
fn live_follows_the_gate_and_new_images_across_a_replacement() {
    let mut rig = live_with_fault(300);
    rig.reopen(Script {
        pace: Pace::RealTime,
        faults: vec![PlannedFault::new(
            Step::Open,
            Fault::Slow(Duration::from_millis(500)),
        )],
        ..Script::default()
    });
    let (mut screen, _terminal, child, _) = rig.armed_keyboard(None);
    let port = live::port(&rig);
    let mut page = live::watch_on(port);
    live::until(&mut page, "armed");
    let (before, _) = page.images();
    let player = live::empty_player(port);
    live::until(&mut page, "recovering");
    let recovery = Instant::now();
    press(&mut screen);
    wait_for(&rig.session, "request");
    while page.state["status"]["last_decline"] != "not armed" {
        page.ask();
        assert_eq!(page.state["status"]["state"], "recovering");
        assert!(recovery.elapsed() < Duration::from_secs(10));
    }
    if let Some(id) = &player {
        wait_for(&rig.session, "recovery-restarting");
        live::selection_paused(port, id);
    }
    live::until(&mut page, "armed");
    let (after, images) = page.images();
    assert_eq!(live::empty_player(port), player);
    assert_eq!(before["session"], after["session"]);
    assert_eq!(before["generation"], "1");
    assert_eq!(after["generation"], "2");
    assert_eq!(page.state["generation"], after["generation"]);
    assert_eq!(images.len(), 2);
    // A cached group from the old acquisition would predate recovery.
    let elapsed_ms = recovery.elapsed().as_secs_f64() * 1000.0;
    for camera in after["cameras"].as_array().unwrap() {
        assert!(camera["age_ms"].as_f64().unwrap() < elapsed_ms);
    }
    press(&mut screen);
    wait_for(&rig.session, "writer-complete");
    let listed = player.map(|id| {
        wait_for(&rig.session, "capacity-released");
        live::select_first(port, &id)
    });
    signal(&child, Signal::INT);
    while page.state["is_over"] != true {
        page.ask();
    }
    let last = rig.finish(child, 0);
    for key in ["saved_valid", "rejected"] {
        assert_eq!(page.state["outcome"][key], 1);
        assert_eq!(last["summary"][key], 1);
    }
    let log = rig.log();
    check_run(&log);
    assert_eq!(events(&log, "preview-ready").len(), 1);
    assert!(events(&log, "preview-failure").is_empty());
    let saved = one(&log, "writer-complete");
    assert_eq!(saved["capture_acquisition_index"], 2);
    if let Some(path) = listed {
        assert_eq!(path, saved["path"]);
    }
    check_window(saved["path"].as_str().unwrap(), 1, None);
    assert_eq!(rig.inspect()["outcome"], "explained");
}

#[test]
fn one_camera_rebuilds_history_for_the_same_camera_after_recovery() {
    let mut rig = Rig::recording();
    rig.select_one_camera();
    rig.script.incidents.push(Incident::CorruptImage {
        camera: CameraName::ALL[3],
        pulse: 80,
    });
    rig.reopen(Script {
        pace: Pace::RealTime,
        front_input: vec![(Duration::from_secs(2), true)],
        ..Script::default()
    });
    let mut recorder = Recorder(Some(rig.start()));
    wait_for(&rig.session, "recovery-started");
    rig.wait_for_event(recorder.child(), "capacity-released", 1);
    signal(recorder.child(), Signal::INT);
    let last = rig.finish(recorder.into_child(), 0);
    assert_eq!(last["summary"]["accepted"], 1);
    assert_eq!(last["summary"]["saved_valid"], 1);
    assert_eq!(rig.board().calls(Step::RaiseAcknowledgement), 1);

    let log = rig.log();
    check_run(&log);
    let history = one(&log, "recovery-history-ready");
    let complete = one(&log, "recovery-complete");
    let request = one(&log, "request");
    assert!(
        history["monotonic_ns"].as_u64().unwrap() <= complete["monotonic_ns"].as_u64().unwrap()
    );
    assert!(complete["monotonic_ns"].as_u64().unwrap() <= request["detected_ns"].as_u64().unwrap());
    let saved = one(&log, "writer-complete");
    assert_eq!(saved["capture_acquisition_index"], 2);
    // The replacement process marks every pixel pattern with the new opening.
    let file = check_stored_window(saved["path"].as_str().unwrap(), 1 << 24, None, 1);
    let camera = &file.contents().cameras[0];
    assert_eq!(camera.name, "camera4");
    assert_eq!(camera.hardware_id.as_deref(), Some("synthetic-1"));
}

#[test]
fn two_missing_opens_then_a_new_request_keeps_the_cut_and_new_images_apart() {
    let mut rig = Rig::damaged_image();
    rig.trigger();
    rig.missing_camera();
    rig.missing_camera();
    rig.reopen(Script {
        pace: Pace::RealTime,
        // The fresh counter sample proving history arrives after about
        // one second. A request at that same instant can precede admission.
        front_input: vec![(Duration::from_secs(2), true)],
        ..Script::default()
    });
    let mut child = rig.start();
    wait_for(&rig.session, "request");
    rig.wait_for_event(&mut child, "recovery-retry", 1);
    rig.wait_for_event(&mut child, "recovery-retry", 2);
    rig.wait_for_event(&mut child, "writer-complete", 1);
    signal(&child, Signal::INT);
    let last = rig.finish(child, 1);
    assert_eq!(last["code"], "capture_invalid", "{last}");
    assert_eq!(last["summary"]["accepted"], 2);
    assert_eq!(last["summary"]["incomplete"], 1);
    assert_eq!(last["summary"]["saved_valid"], 1);
    assert_eq!(rig.board().calls(Step::Open), 4);
    assert_eq!(rig.board().calls(Step::StartTriggers), 2);

    let log = rig.log();
    check_run(&log);
    let retries = events(&log, "recovery-retry");
    assert_eq!(retries.len(), 2);
    for (index, retry) in retries.iter().enumerate() {
        assert_eq!(retry["acquisition_index"], 2);
        assert_eq!(retry["episode_attempts"], index + 1);
    }
    let complete = one(&log, "recovery-complete");
    assert_eq!(complete["episode_attempts"], 3);
    assert_eq!(complete["trigger_gate_open"], true);
    assert_eq!(complete["trigger_eligible"], true);
    let fresh = events(&log, "request").pop().unwrap();
    assert_eq!(fresh["decision"], "accepted");
    assert!(fresh["detected_ns"].as_u64().unwrap() >= complete["monotonic_ns"].as_u64().unwrap());
    let mut replacement = log.iter().filter(|line| line["acquisition_index"] == 2);
    for name in [
        "recovery-retry",
        "recovery-retry",
        "front-gpio-startup",
        "startup",
        "hardware-configuration",
        "acknowledgement-startup",
        "recovery-history-ready",
        "recovery-complete",
        "lifecycle",
        "request",
        "writer-complete",
        "shutdown-complete",
    ] {
        let event = replacement
            .find(|line| line["event"] == name)
            .unwrap_or_else(|| panic!("missing or out of order: {name}"));
        if name == "lifecycle" {
            assert_eq!(event["state"], "armed");
        }
    }

    let cut = one(&log, "segment-incomplete");
    assert!(cut["event_id"].as_str().unwrap().ends_with("clip-0001.h5"));
    assert_eq!(cut["capture_acquisition_index"], 1);
    check_window(cut["path"].as_str().unwrap(), 0, Some(&cut["frame_counts"]));
    let saved = one(&log, "writer-complete");
    assert!(saved["path"].as_str().unwrap().ends_with("clip-0002.h5"));
    assert_eq!(saved["capture_acquisition_index"], 2);
    check_window(saved["path"].as_str().unwrap(), 3, None);
    assert_eq!(one(&log, "shutdown-complete")["summary"], last["summary"]);
    let report = rig.inspect();
    assert_eq!(report["outcome"], "explained", "{report}");
    assert_eq!(report["summary"]["request_states"]["incomplete"], 1);
    assert_eq!(report["summary"]["request_states"]["valid"], 1);
}

#[test]
fn a_crash_requires_cleanup_and_the_old_writer_keeps_its_slot_until_it_finishes() {
    let mut rig = Rig::recording();
    rig.trigger();
    rig.script.faults.push(PlannedFault::new(
        Step::TakeImage {
            camera: CameraName::ALL[0],
            pulse: 200,
        },
        Fault::Crash,
    ));
    rig.reopen(Script {
        faults: vec![PlannedFault::new(Step::Open, Fault::Print(50))],
        pace: Pace::RealTime,
        ..Script::default()
    });
    let mut child = rig.with_stall(start("", &rig.session), "wait for release");
    wait_for(&rig.session, "writer-start");
    rig.wait_for_event(&mut child, "recovery-history-ready", 1);
    fs::write(rig.session.directory.path().join("waiting"), "").unwrap();
    rig.wait_for_event(&mut child, "recovery-complete", 1);
    signal(&child, Signal::TERM);
    let last = rig.finish(child, 0);
    // A clean replacement has no camera failure to explain.
    let errors = rig.output("stderr");
    assert!(!errors.contains("Camera program: vvv"), "{errors}");
    assert_eq!(last["summary"]["saved_valid"], 1);
    assert!(rig.board().has_begun(Step::CleanUp));
    assert_eq!(rig.board().calls(Step::Open), 2);
    let log = rig.log();
    check_run(&log);
    assert_eq!(events(&log, "startup")[1]["outstanding_segments"], 1);
    assert_eq!(
        one(&log, "recovery-history-ready")["outstanding_segments"],
        1
    );
    assert_eq!(one(&log, "recovery-complete")["outstanding_segments"], 0);
    let writer = one(&log, "writer-complete");
    assert_eq!(writer["acquisition_index"], 2);
    assert_eq!(writer["capture_acquisition_index"], 1);
    assert_eq!(writer["event_id"], one(&log, "writer-start")["event_id"]);
    check_images(writer["path"].as_str().unwrap());
    assert_eq!(rig.inspect()["outcome"], "explained");
}

fn check_greeting_output(status: &str, errors: &str) {
    for source in ["stdout", "stderr"] {
        let text = format!("synthetic {source} before greeting");
        assert!(!status.contains(&text), "{status}");
        assert!(
            errors.contains(&format!("Camera program: {text}")),
            "{errors}"
        );
    }
}

#[test]
fn a_failed_greeting_keeps_camera_output_off_the_status_and_log() {
    // At startup the greeting precedes the survey and the run directory.
    let rig = Rig::recording();
    let mut command = rig.record();
    command.env("SIMULATED_NO_HELLO_AFTER_OPENS", "0");
    let output = rig.refused_before_survey(command, "camera program did not answer");
    assert!(!rig.board().is_safe());
    check_greeting_output(text(&output.stdout), text(&output.stderr));

    // During recovery the previous helper has already released the board.
    let rig = Rig::damaged_image();
    let mut command = start("", &rig.session);
    rig.configure(&mut command);
    command.env("SIMULATED_NO_HELLO_AFTER_OPENS", "1");
    rig.finish(rig.spawn(command), 3);
    assert_eq!(rig.board().calls(Step::Open), 1);
    rig.check_greeting_diagnostics();
}

#[test]
fn the_replacement_reports_its_own_camera_diagnostics_after_a_crash() {
    let image = |pulse| Step::TakeImage {
        camera: CameraName::ALL[0],
        pulse,
    };
    let mut rig = Rig::recording();
    rig.script
        .faults
        .push(PlannedFault::new(image(30), Fault::Crash));
    // At 125 Hz, pulse 375 is three seconds after the new start.
    rig.reopen(Script {
        pace: Pace::RealTime,
        faults: vec![
            PlannedFault::new(Step::Open, Fault::Print(200)),
            PlannedFault::new(image(375), Fault::Print(50)),
            PlannedFault::new(
                image(375),
                Fault::Fail("replacement image unavailable".into()),
            ),
        ],
        ..Script::default()
    });
    let mut child = rig.start();
    wait_for(&rig.session, "recovery-started");
    rig.wait_for_event(&mut child, "recovery-complete", 1);
    rig.wait_for_event(&mut child, "recovery-restarting", 2);
    signal(&child, Signal::INT);
    rig.finish(child, 0);
    assert_eq!(rig.board().calls(Step::Open), 2);
    let errors = rig.output("stderr");
    assert_eq!(errors.matches("Camera program: vvv").count(), 2, "{errors}");
}

#[test]
fn stop_during_the_retry_delay_keeps_the_empty_run_without_another_open() {
    let mut rig = Rig::damaged_image();
    rig.missing_camera();
    rig.reopen(Script::default());
    let mut child = rig.start();
    wait_for(&rig.session, "recovery-started");
    rig.wait_for_event(&mut child, "recovery-retry", 1);
    signal(&child, Signal::INT);
    let last = rig.finish(child, 0);
    assert_eq!(last["summary"]["accepted"], 0);
    assert_eq!(rig.board().calls(Step::Open), 2);
    assert_eq!(rig.board().calls(Step::StartTriggers), 1);
    let log = rig.log();
    assert_eq!(one(&log, "recovery-cancelled")["episode_attempts"], 1);
    assert!(events(&log, "recovery-complete").is_empty());
    assert!(events(&log, "recovery-failed").is_empty());
    assert_eq!(one(&log, "shutdown-complete")["acquisition_index"], 2);
    assert_eq!(rig.inspect()["outcome"], "explained");
}

fn terminal(rig: &Rig, code: i32, reason: &str, attempts: usize) {
    let last = rig.finish(rig.start(), code);
    assert_eq!(last["code"], reason, "{last}");
    assert_eq!(rig.board().calls(Step::Open), attempts + 1);
    assert_eq!(rig.board().calls(Step::StartTriggers), 1);
    let log = rig.log();
    assert_eq!(one(&log, "recovery-failed")["episode_attempts"], attempts);
    assert!(events(&log, "recovery-retry").is_empty());
    assert!(events(&log, "recovery-complete").is_empty());
}

#[test]
fn a_different_gain_within_tolerance_never_starts_pulses() {
    let mut rig = Rig::damaged_image();
    rig.reopen(Script {
        faults: vec![PlannedFault::new(Step::Open, Fault::Print(50))],
        different_settings: vec![DifferentSetting {
            camera: CameraName::ALL[0],
            setting: Setting::Gain,
            value: 0.0005,
        }],
        ..Script::default()
    });
    terminal(&rig, 3, "hardware_unavailable", 1);
    let errors = rig.output("stderr");
    assert_eq!(errors.matches("Camera program: vvv").count(), 2, "{errors}");
}

#[test]
fn the_text_of_a_missing_camera_error_does_not_allow_a_retry() {
    let mut rig = Rig::damaged_image();
    let message = CameraError::CamerasMissing {
        missing: vec!["synthetic-1".into()],
    }
    .to_string();
    rig.reopen(Script {
        faults: vec![
            PlannedFault::new(Step::Open, Fault::Print(50)),
            PlannedFault::new(Step::Open, Fault::Fail(message)),
        ],
        ..Script::default()
    });
    terminal(&rig, 1, "acquisition_failed", 1);
    let errors = rig.output("stderr");
    assert_eq!(errors.matches("Camera program: vvv").count(), 2, "{errors}");
}

#[test]
fn a_failed_camera_close_ends_recovery_before_reopening() {
    let mut rig = Rig::damaged_image();
    rig.script.faults.push(PlannedFault::new(
        Step::Close,
        Fault::Fail("camera release failed".into()),
    ));
    terminal(&rig, 3, "hardware_unavailable", 0);
}

#[test]
fn an_unsafe_close_preserves_the_missing_camera_reason_without_retrying() {
    let mut rig = Rig::damaged_image();
    let missing = vec!["synthetic-1".into()];
    rig.reopen(Script {
        absent: missing.clone(),
        faults: vec![PlannedFault::new(
            Step::MakeSafe,
            Fault::Fail("could not stop outputs".into()),
        )],
        ..Script::default()
    });
    terminal(&rig, 3, "hardware_unavailable", 1);
    let reason = CameraError::CamerasMissing { missing }.to_string();
    let log = rig.log();
    assert!(
        events(&log, "notice")
            .iter()
            .any(|e| e["message"] == reason),
        "{log:?}"
    );
    let failures = events(&log, "cleanup-failure");
    assert_eq!(failures.len(), 1, "{log:?}");
    let close = failures[0];
    assert_eq!(close["acquisition_index"], 2);
    assert_eq!(close["stage"], "recording-hardware-close");
    assert_eq!(close["error_type"], "hardware");
    let message = close["message"].as_str().unwrap();
    for expected in ["Front GPO0", "Front GPO1", "could not stop outputs"] {
        assert_eq!(message.matches(expected).count(), 1, "{message}");
    }
    assert!(rig.output("stderr").contains("could not stop outputs"));

    // The failed close prevents another open even though the separate
    // cleanup established that the outputs are now safe.
    assert!(rig.board().has_begun(Step::CleanUp));
    let end = one(&log, "shutdown-complete");
    assert_eq!(end["frame_triggers_stopped"], true);
    assert_eq!(end["acknowledgement_output"], "low");
}

#[test]
fn a_failed_release_takes_precedence_over_the_failed_open() {
    let mut rig = Rig::damaged_image();
    rig.reopen(Script {
        faults: vec![
            PlannedFault::new(Step::Open, Fault::Fail("opening failed after use".into()))
                .after_effect(),
        ],
        ..Script::default()
    });
    let child = rig.start();
    let last = rig.finish(child, 3);
    assert_eq!(last["code"], "hardware_unavailable", "{last}");
    let log = rig.log();
    let failures = events(&log, "cleanup-failure");
    assert_eq!(failures.len(), 1, "{log:?}");
    let message = failures[0]["message"].as_str().unwrap();
    for expected in [
        "Front GPO0",
        "Front GPO1",
        "camera release",
        "opening failed after use",
    ] {
        assert_eq!(message.matches(expected).count(), 1, "{message}");
    }
    assert!(rig.board().has_begun(Step::CleanUp));
    assert_eq!(rig.board().calls(Step::StartTriggers), 1);
    assert!(events(&log, "recovery-retry").is_empty());
}

#[test]
fn failed_release_overrides_a_capture_fault_even_with_recovery_disabled() {
    let mut rig = Rig::damaged_image();
    rig.without_recovery();
    rig.script.faults.push(PlannedFault::new(
        Step::Close,
        Fault::Fail("camera release failed".into()),
    ));
    let last = rig.finish(rig.start(), 3);
    assert_eq!(last["code"], "hardware_unavailable", "{last}");
    assert_eq!(rig.board().calls(Step::Open), 1);
    let log = rig.log();
    assert!(
        one(&log, "cleanup-failure")
            .to_string()
            .contains("camera release failed")
    );
    assert!(one(&log, "integrity-fault")["reason"].is_string());
    assert!(events(&log, "recovery-started").is_empty());
}
