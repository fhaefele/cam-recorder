//! A replacement uses a new process. Lock then starts the same cameras again.

use super::*;

fn readback(gain: f64) -> Script {
    Script {
        pace: Pace::RealTime,
        different_settings: vec![DifferentSetting {
            camera: CameraName::ALL[0],
            setting: Setting::Gain,
            value: gain,
        }],
        ..Script::default()
    }
}

fn candidate(gain_read_back: f64) -> Rig {
    let mut rig = live::configured("port = 0");
    rig.reopen(readback(gain_read_back));
    rig
}

fn apply(rig: &Rig) -> Operator {
    apply_for_camera(rig, "camera1")
}

fn apply_for_camera(rig: &Rig, camera: &str) -> Operator {
    let tab = Operator::claim(rig);
    tab.send("unlock");
    let status = tab.completed("unlock");
    assert_eq!(status["phase"], "Unlocked");
    let mut draft = status["draft"].clone();
    draft["frame_rate_hz"] = json!(100);
    draft["cameras"][camera]["gain_db"] = json!(2);
    tab.post("stage", json!({"stage": draft}));
    let staged = tab.completed("stage");
    assert_eq!(staged["has_unapplied_changes"], true);
    assert_eq!(staged["applied"]["frame_rate_hz"], 125.0);
    tab.send("apply");
    tab
}

fn still_unlocked(rig: &Rig, status: &Value) {
    assert_eq!(status["phase"], "Unlocked");
    assert_eq!(status["cameras"]["state"], "Verified");
    // Make sure the new cameras really deliver before trying to record.
    let mut page = live::watch(rig);
    let (header, images) = page.images();
    // Retirement invalidates old pictures. Only a committed change also
    // invalidates display requests made before its new settings were known.
    let generation = if status["revision"] == 1 { "3" } else { "2" };
    assert_eq!(header["generation"], generation);
    assert_eq!(images.len(), 2);
}

#[test]
fn lock_records_the_applied_readback_and_its_snapshot() {
    // A small difference within tolerance must reach the recording.
    let rig = candidate(2.0005);
    let (mut screen, _terminal, mut recorder, _) = rig.guarded_keyboard(None);
    let original = fs::read(&rig.session.config).unwrap();
    let player = live::empty_player(live::port(&rig));
    let tab = apply(&rig);
    rig.wait_for_event(recorder.child(), "configuration-applied", 1);
    let status = tab.completed("apply");
    assert_eq!(status["revision"], 1);
    assert_eq!(status["applied"]["frame_rate_hz"], 100.0);
    assert_eq!(status["applied"]["cameras"]["camera1"]["gain_db"], 2.0005);
    assert_eq!(status["has_unsaved_changes"], true);
    assert_eq!(status["has_unapplied_changes"], false);
    still_unlocked(&rig, &status);
    assert_eq!(live::empty_player(tab.port), player);
    try_while_disabled(&rig, &mut screen, 1);

    tab.send("lock");
    let locked = tab.wait("lock", |s| s["phase"] == "Locked");
    assert_eq!(locked["revision"], 1);
    assert_eq!(live::empty_player(tab.port), player);
    record_and_verify(&rig, &mut screen, recorder, &original);
}

#[test]
fn one_camera_keeps_its_identity_through_live_tuning_recording_and_playback() {
    // The second camera remains connected but does not belong to this session.
    let mut rig = live::configured("port = 0");
    rig.select_one_camera();
    rig.reopen(Script {
        pace: Pace::RealTime,
        ..Script::default()
    });
    let (mut screen, _terminal, mut recorder, _) = rig.guarded_keyboard(None);
    let tab = apply_for_camera(&rig, "camera4");
    rig.wait_for_event(recorder.child(), "configuration-applied", 1);
    let status = tab.completed("apply");
    let cameras = status["applied"]["cameras"].as_object().unwrap();
    assert_eq!(cameras.len(), 1);
    assert_eq!(cameras["camera4"]["gain_db"], 2.0);
    let (header, images) = live::watch(&rig).images();
    assert_eq!(images.len(), 1);
    assert_eq!(header["cameras"][0]["name"], "camera4");
    try_while_disabled(&rig, &mut screen, 1);

    tab.send("lock");
    tab.wait("lock", |s| s["phase"] == "Locked");
    let player = live::empty_player(tab.port);
    press(&mut screen);
    rig.wait_for_event(recorder.child(), "capacity-released", 1);
    let listed = player.map(|id| live::select_first_for(tab.port, &id, &["camera4"]));
    signal(recorder.child(), Signal::INT);
    let last = rig.finish(recorder.into_child(), 0);
    assert_eq!(last["summary"]["saved_valid"], 1);
    assert_eq!(last["summary"]["rejected"], 1);
    assert_eq!(rig.board().calls(Step::RaiseAcknowledgement), 1);

    let log = rig.log();
    let saved = one(&log, "writer-complete");
    assert_eq!(saved["configuration_revision"], 1);
    if let Some(path) = listed {
        assert_eq!(path, saved["path"]);
    }
    // The new camera process marks its pixels. Lock resets only the frame IDs.
    let before_lock = events(&log, "acquisition-stopped")[1];
    let pulses = before_lock["frame_ids"]["synthetic-1"].as_u64().unwrap();
    let file = check_stored_window(saved["path"].as_str().unwrap(), (1 << 24) + pulses, None, 1);
    assert_eq!(file.contents().cameras[0].name, "camera4");
    assert_eq!(rig.inspect()["outcome"], "complete");
}

#[test]
#[ignore = "needs a Chromium"]
fn live_sidebar_records_the_confirmed_settings_after_lock() {
    let rig = candidate(2.0005);
    let mut tab = Chromium::start();
    let (mut screen, _terminal, mut recorder, _) = rig.guarded_keyboard(None);
    let original = fs::read(&rig.session.config).unwrap();
    tab.open(&format!("http://127.0.0.1:{}/", live::port(&rig)));
    click(&mut tab, "#show-settings");
    tab.wait_for("document.querySelector('#phase').textContent === 'Locked'");
    click(&mut tab, "#claim");
    click(&mut tab, "#unlock");
    tab.wait_for("document.querySelector('#phase').textContent.startsWith('Unlocked')");
    tab.run(
        "const field = name => document.getElementsByName(name)[0];
         const edit = (name, value) => {
             const input = field(name);
             if (input.disabled || !input.getClientRects().length) throw Error(name);
             input.value = value;
             input.dispatchEvent(new Event('input', {bubbles: true}));
         };
         edit('hardware.frame_rate_hz', 100);
         edit('camera1.gain_db', 2)",
    );
    click(&mut tab, "#stage-edits");
    tab.wait_for("!document.querySelector('#apply').disabled");
    assert_eq!(tab.run("document.querySelector('#lock').disabled"), true);
    click(&mut tab, "#apply");
    rig.wait_for_event(recorder.child(), "configuration-applied", 1);
    tab.wait_for(
        "document.querySelector('#verification').textContent.includes('Revision 1 · Verified')
         && document.querySelector('#phase').textContent.startsWith('Unlocked')
         && field('camera1.gain_db').closest('.field').textContent.includes('Applied 2.0005')",
    );
    try_while_disabled(&rig, &mut screen, 1);
    click(&mut tab, "#lock");
    tab.wait_for("document.querySelector('#phase').textContent === 'Locked'");
    record_and_verify(&rig, &mut screen, recorder, &original);
}

fn record_and_verify(rig: &Rig, screen: &mut File, mut recorder: Recorder, original: &[u8]) {
    let port = live::port(rig);
    let player = live::empty_player(port);
    press(screen);
    wait_for(&rig.session, "capacity-released");
    let listed = player.map(|id| live::select_first(port, &id));
    signal(recorder.child(), Signal::INT);
    let last = rig.finish(recorder.into_child(), 0);
    assert_eq!(last["summary"]["saved_valid"], 1);
    assert_eq!(last["summary"]["rejected"], 1);
    assert_eq!(fs::read(&rig.session.config).unwrap(), original);
    let log = rig.log();
    if let Some(path) = listed {
        assert_eq!(path, one(&log, "writer-complete")["path"]);
    }
    check_applied_recording(rig, &log, 2, "complete");
}

#[test]
fn recovery_reopens_the_applied_snapshot_before_lock_and_recording() {
    let mut rig = live::configured("port = 0");
    // Only the process opened by Apply loses a frame. Recovery has to
    // reproduce the same gain readback from the original tuning request.
    let mut candidate = readback(2.0005);
    candidate.incidents.push(Incident::CorruptImage {
        camera: CameraName::ALL[0],
        pulse: 300,
    });
    rig.reopen(candidate);
    rig.reopen(readback(2.0005));
    let (mut screen, _terminal, mut child, _) = rig.armed_keyboard(None);
    let tab = apply(&rig);
    rig.wait_for_event(&mut child, "configuration-applied", 1);
    let applied = tab.completed("apply");
    assert_eq!(applied["revision"], 1);
    assert_eq!(applied["applied"]["cameras"]["camera1"]["gain_db"], 2.0005);

    rig.wait_for_event(&mut child, "recovery-complete", 1);
    let recovered = tab.wait("apply", |s| s["cameras"]["state"] == "Verified");
    assert_eq!(recovered["phase"], "Unlocked");
    assert_eq!(recovered["revision"], 1);
    assert_eq!(recovered["applied"], applied["applied"]);
    try_while_disabled(&rig, &mut screen, 1);
    tab.send("lock");
    let locked = tab.wait("lock", |s| s["phase"] == "Locked");
    assert_eq!(locked["revision"], 1);
    press(&mut screen);
    wait_for(&rig.session, "capacity-released");
    signal(&child, Signal::INT);
    let last = rig.finish(child, 0);
    assert_eq!(last["summary"]["saved_valid"], 1);
    assert_eq!(last["summary"]["rejected"], 1);

    let log = rig.log();
    assert_eq!(one(&log, "recovery-started")["acquisition_index"], 2);
    let complete = one(&log, "recovery-complete");
    assert_eq!(complete["acquisition_index"], 3);
    assert_eq!(complete["configuration_revision"], 1);
    assert_eq!(complete["trigger_gate_open"], false);
    assert_eq!(complete["trigger_eligible"], false);
    assert_eq!(one(&log, "tuning-locked")["acquisition_index"], 4);
    check_applied_recording(&rig, &log, 3, "explained");
}

fn check_applied_recording(rig: &Rig, log: &[Value], opens: usize, outcome: &str) {
    // Lock starts a fresh acquisition in the last open process.
    let locked = opens + 1;
    let board = rig.board();
    assert_eq!(board.calls(Step::Open), opens);
    assert_eq!(board.calls(Step::StartTriggers), locked);
    assert_eq!(board.calls(Step::RaiseAcknowledgement), 1);
    assert_eq!(events(log, "configuration-applied").len(), 1);
    let applied = one(log, "configuration-applied");
    assert_eq!(applied["acquisition_index"], 2);
    assert_eq!(applied["configuration_revision"], 1);
    assert_eq!(
        applied["requested_configuration"]["camera1"]["gain_db"],
        2.0
    );
    let path = rig
        .session
        .run_directory()
        .join("effective-session-0001.toml");
    assert_eq!(applied["snapshot"], path.to_str().unwrap());
    let saved = cam_recorder_config::load(&path).unwrap().session;
    let settings: Value = serde_json::from_str(saved.canonical_json()).unwrap();
    assert_eq!(settings, applied["resolved_configuration"]);
    assert_eq!(settings["camera1"]["gain_db"], 2.0005);
    assert_eq!(settings["hardware"]["frame_rate_hz"], 100.0);
    assert_eq!(
        saved.sha256(),
        applied["configuration_sha256"].as_str().unwrap()
    );
    let startups = events(log, "startup");
    let hardware = events(log, "hardware-configuration");
    assert_eq!(startups.len(), locked);
    assert_eq!(hardware.len(), locked);
    for index in 1..locked {
        let startup = startups[index];
        assert_eq!(startup["acquisition_index"], index + 1);
        assert_eq!(startup["configuration_revision"], 1);
        assert_eq!(
            hardware[index]["cameras"]["synthetic-1"]["camera"]["gain"],
            2.0005
        );
        for field in ["requested_configuration", "resolved_configuration"] {
            assert_eq!(startup[field], applied[field], "{field}");
        }
        assert_eq!(startup["effective_configuration_path"], applied["snapshot"]);
        assert_eq!(startup["configuration_sha256"], saved.sha256());
        assert_ne!(startup["requested_configuration_sha256"], saved.sha256());
    }

    let requests = events(log, "request");
    assert_eq!(requests[0]["decision"], "tuning");
    assert_eq!(requests[1]["decision"], "accepted");
    // Each open marks its pixels. Lock resets frame IDs while keeping
    // the pulses already delivered by the last open.
    let previous = events(log, "acquisition-stopped")[opens - 1];
    let pulses = previous["frame_ids"]["synthetic-1"].as_u64().unwrap();
    assert_eq!(previous["frame_ids"]["synthetic-2"], pulses);
    check_window_after(
        requests[1]["event_id"].as_str().unwrap(),
        (((opens - 1) as u64) << 24) + pulses,
        None,
    );

    let report = rig.inspect();
    assert_eq!(report["outcome"], outcome, "{report}");
    let request = &report["requests"][0];
    assert_eq!(request["state"], "valid");
    assert_eq!(request["event_id"], requests[1]["event_id"]);
    assert_eq!(request["capture_acquisition_index"], locked);
    assert_eq!(request["configuration_revision"], 1);
    let stored = &report["artifacts"][0]["configuration"];
    assert_eq!(stored, &report["runtime"]["configuration_revisions"][1]);
    assert_eq!(stored["configuration_revision"], 1);
    assert_eq!(stored["configuration_sha256"], saved.sha256());
    assert_eq!(stored["fps"], 100.0);
}

#[test]
fn stopping_while_apply_waits_for_an_open_cancels_the_replacement() {
    let rig = candidate(2.0);
    rig.without_recovery();
    let (_screen, _terminal, mut recorder, _) = rig.guarded_keyboard(None);
    let _tab = apply(&rig);
    rig.wait_for_message("Opening the camera group in", recorder.child());
    signal(recorder.child(), Signal::TERM);
    let last = rig.finish(recorder.into_child(), 0);
    assert_eq!(last["summary"]["accepted"], 0);

    let board = rig.board();
    assert!(board.is_safe() && board.closed);
    assert_eq!(board.calls(Step::Open), 1);
    assert_eq!(board.calls(Step::StartTriggers), 1);
    assert_eq!(board.calls(Step::RaiseAcknowledgement), 0);
    let log = rig.log();
    assert_eq!(events(&log, "tuning-restarting").len(), 1);
    assert!(events(&log, "configuration-applied").is_empty());
    assert_eq!(one(&log, "shutdown-requested")["reason"], "sigterm");
    assert_eq!(
        one(&log, "shutdown-complete")["acknowledgement_output"],
        "low"
    );
}

#[test]
fn a_failed_greeting_during_apply_stops_safely_and_explains_itself_on_stderr() {
    let rig = candidate(2.0);
    let mut command = start("", &rig.session);
    rig.configure(&mut command);
    command.env("SIMULATED_NO_HELLO_AFTER_OPENS", "1");
    let child = rig.spawn(command);
    wait_for(&rig.session, "trigger-eligibility");
    let _tab = apply(&rig);
    let last = rig.finish(child, 3);
    assert_eq!(last["code"], "hardware_unavailable", "{last}");
    let board = rig.board();
    assert_eq!(board.calls(Step::Open), 1);
    assert_eq!(board.calls(Step::StartTriggers), 1);
    assert_eq!(board.calls(Step::RaiseAcknowledgement), 0);
    assert!(board.is_safe() && board.closed);
    let log = rig.log();
    assert_eq!(events(&log, "tuning-restarting").len(), 1);
    assert!(events(&log, "configuration-applied").is_empty());
    assert_eq!(events(&log, "startup").len(), 1);
    let end = one(&log, "shutdown-complete");
    assert_eq!(end["acknowledgement_output"], "low");
    assert_eq!(end["frame_triggers_stopped"], true);
    rig.check_greeting_diagnostics();
}

#[test]
fn a_different_board_with_an_unusable_rate_cannot_trigger_a_restore() {
    let mut rig = live::configured("port = 0");
    let mut changed = inventory();
    changed.board.serial.push_str("-other");
    // Make the proposed rate unusable as well. A settings refusal on its
    // own would ask the recorder to restore the previous revision.
    changed.connection.as_mut().unwrap().current = PciLink {
        gigatransfers_per_s: 0.0001,
        lanes: 1,
    };
    rig.reopen(Script {
        faults: vec![PlannedFault::new(Step::Open, Fault::Print(50))],
        inventory: Some(changed),
        ..Script::default()
    });
    // Count even an unsuccessful third open on the simulated board.
    rig.reopen(Script {
        faults: vec![PlannedFault::new(
            Step::Open,
            Fault::Fail("unexpected restore".into()),
        )],
        ..Script::default()
    });
    let (_screen, _terminal, child, _) = rig.armed_keyboard(None);
    let _tab = apply(&rig);
    let last = rig.finish(child, 3);
    assert_eq!(last["code"], "hardware_unavailable", "{last}");
    assert!(
        last["message"].as_str().unwrap().contains("camera group"),
        "{last}"
    );
    let board = rig.board();
    assert_eq!(board.calls(Step::Open), 2);
    assert_eq!(board.calls(Step::StartTriggers), 1);
    assert_eq!(board.calls(Step::RaiseAcknowledgement), 0);
    assert!(board.is_safe() && board.closed);
    let log = rig.log();
    assert!(events(&log, "configuration-applied").is_empty());
    assert_eq!(events(&log, "startup").len(), 1);
    let end = one(&log, "shutdown-complete");
    assert_eq!(end["acknowledgement_output"], "low");
    assert_eq!(end["frame_triggers_stopped"], true);
    let errors = rig.output("stderr");
    assert_eq!(errors.matches("Camera program: vvv").count(), 2, "{errors}");
}

#[test]
fn a_refused_readback_restores_the_original_settings_without_arming() {
    // This gain is too far from the request. Opening the candidate fails.
    let mut rig = candidate(3.0);
    rig.reopen(Script {
        pace: Pace::RealTime,
        ..Script::default()
    });
    let (mut screen, _terminal, mut child, _) = rig.armed_keyboard(None);
    let tab = apply(&rig);
    // Each new open observes its own 12 s interval. A failed operation
    // alone does not mean that restoration has completed.
    rig.wait_for_event(&mut child, "tuning-operation-failed", 1);
    try_while_disabled(&rig, &mut screen, 1);
    rig.wait_for_event(&mut child, "startup", 2);
    let status = tab.wait("apply", |s| s["phase"] == "Unlocked");
    assert_eq!(status["outcome"]["state"], "failed", "{status}");
    assert_eq!(status["revision"], 0);
    assert_eq!(status["applied"]["frame_rate_hz"], 125.0);
    assert_eq!(status["applied"]["cameras"]["camera1"]["gain_db"], 0.0);
    assert_eq!(status["draft"]["cameras"]["camera1"]["gain_db"], 2.0);
    still_unlocked(&rig, &status);
    try_while_disabled(&rig, &mut screen, 2);
    signal(&child, Signal::INT);
    let last = rig.finish(child, 0);
    assert_eq!(last["summary"]["accepted"], 0);
    assert_eq!(last["summary"]["rejected"], 2);
    let board = rig.board();
    assert_eq!(board.calls(Step::Open), 3);
    assert_eq!(board.calls(Step::StartTriggers), 2);
    assert_eq!(board.calls(Step::RaiseAcknowledgement), 0);

    let log = rig.log();
    let failure = one(&log, "tuning-operation-failed");
    assert_eq!(failure["operation"], "apply");
    assert_eq!(failure["action"], "apply");
    assert!(events(&log, "configuration-applied").is_empty());
    assert!(events(&log, "tuning-locked").is_empty());
    let mut after = log
        .iter()
        .skip_while(|e| e["event"] != "tuning-operation-failed");
    for name in ["request", "startup", "request"] {
        assert!(
            after.any(|e| e["event"] == name),
            "missing or out of order {name}"
        );
    }
    for request in events(&log, "request") {
        assert_eq!(request["decision"], "tuning");
    }
    let startups = events(&log, "startup");
    assert_eq!(startups.len(), 2);
    assert_eq!(startups[1]["configuration_revision"], 0);
    for field in [
        "resolved_configuration",
        "configuration_sha256",
        "effective_configuration_path",
    ] {
        assert_eq!(startups[0][field], startups[1][field], "{field}");
    }
    let report = rig.inspect();
    assert_eq!(report["outcome"], "complete", "{report}");
    assert_eq!(report["summary"]["artifact_count"], 0);
    assert_eq!(
        report["runtime"]["configuration_revisions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn a_failed_restore_reports_the_storage_error_and_stops() {
    let mut rig = candidate(3.0);
    rig.reopen(Script {
        pace: Pace::RealTime,
        ..Script::default()
    });
    let (_screen, _terminal, mut child, _) = rig.armed_keyboard(None);
    let _tab = apply(&rig);
    rig.wait_for_event(&mut child, "tuning-operation-failed", 1);

    // Keep the open log writable but make the space check fail when
    // Restore requests its pool. The previous Apply was already refused.
    let directory = rig.session.directory.path().join("recordings");
    let moved = directory.with_file_name("offline");
    fs::rename(&directory, &moved).unwrap();
    let last = rig.finish(child, 1);
    fs::rename(&moved, &directory).unwrap();
    // The final directory check takes precedence. The original failure
    // must still have reached the operator before shutdown.
    assert_eq!(last["code"], "publication_failed");
    let shown = lines(rig.output("stdout").as_bytes());
    assert!(
        shown
            .iter()
            .take_while(|e| e["event"] != "shutdown-complete")
            .any(|e| e["event"] == "notice"
                && e["message"]
                    .as_str()
                    .is_some_and(|text| text.contains("Cannot measure free disk space"))),
        "{shown:?}"
    );
    let board = rig.board();
    assert_eq!(board.calls(Step::Open), 3);
    assert_eq!(board.calls(Step::StartTriggers), 1);
    assert_eq!(board.calls(Step::RaiseAcknowledgement), 0);
    let log = rig.log();
    assert!(events(&log, "configuration-applied").is_empty());
    assert_eq!(events(&log, "startup").len(), 1);
}
