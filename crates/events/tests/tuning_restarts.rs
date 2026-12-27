//! A planned camera replacement in a session that also supports recovery.

mod common;

use cam_recorder_events::Outcome;
use common::{Recorder, judge, judge_log, read};
use serde_json::{Value, json};

fn verify(lines: &[Value], expected: Option<Outcome>) {
    let events: Vec<_> = lines.iter().map(|one| read(one).unwrap()).collect();
    assert_eq!(judge_log(lines), expected, "{lines:?}");
    assert_eq!(judge(&events), expected, "{lines:?}");
}

fn unlocked() -> Recorder {
    let mut run = Recorder::new();
    run.open();
    run.accept();
    run.capture(true);
    run.finish(None);
    run.emit("tuning-unlocked", json!({"explicit_restarts": true}));
    run
}

fn restart(run: &mut Recorder) {
    run.close(false);
    run.emit(
        "tuning-restarting",
        json!({"next_acquisition_index": run.acquisition + 1}),
    );
    run.acquisition += 1;
}

fn start(run: &mut Recorder) {
    run.emit("front-gpio-startup", json!({}));
    run.emit_startup();
    if let Some(applied) = run
        .events
        .iter()
        .rev()
        .find(|line| line["event"] == "configuration-applied")
        .cloned()
    {
        for field in ["requested_configuration", "configuration_sha256"] {
            run.events.last_mut().unwrap()[field] = applied[field].clone();
        }
    }
    run.emit("hardware-configuration", json!({}));
    run.emit("acknowledgement-startup", json!({}));
}

fn applied() -> Recorder {
    let mut run = unlocked();
    restart(&mut run);
    run.emit_settings([3, 5]);
    start(&mut run);
    run.reject();
    let request = run.events.last_mut().unwrap().as_object_mut().unwrap();
    request.insert("decision".into(), json!("tuning"));
    request.insert("rejection_reason".into(), json!("tuning"));
    request.insert("outstanding_segments".into(), json!(0));
    request.remove("rejection_limit");
    request.remove("acknowledgement_route_startup");
    run
}

fn tuned() -> Recorder {
    let mut run = applied();
    // Discard the images shown while editing. Lock uses the same revision.
    restart(&mut run);
    start(&mut run);
    run.emit("tuning-locked", run.history());
    run.accept();
    run.stop()
}

#[test]
fn apply_and_lock_keep_the_first_recording_and_use_the_new_window() {
    let run = tuned();
    verify(&run.events, Some(Outcome::Ok));
    assert_eq!(run.last("capture-complete")["frame_counts"]["SYN-LEFT"], 8);
    assert_eq!(run.last("writer-complete")["capture_acquisition_index"], 3);
    assert_eq!(run.last("writer-complete")["configuration_revision"], 1);
    let at = run.place("tuning-locked");
    verify(&run.events[..at], None);
    for name in [
        "tuning-unlocked",
        "tuning-restarting",
        "configuration-applied",
        "startup",
        "hardware-configuration",
        "acknowledgement-startup",
        "tuning-locked",
    ] {
        let mut lines = run.events.clone();
        lines.remove(run.place(name));
        verify(&lines, None);
    }
}

#[test]
fn neither_an_unsafe_stop_nor_a_missing_release_allows_a_clean_restart() {
    let run = tuned();
    for (name, field, value) in [
        ("capacity-released", "outstanding_segments", json!(1)),
        ("tuning-unlocked", "explicit_restarts", json!(false)),
        ("acquisition-stopped", "trigger_eligible", json!(true)),
        ("acquisition-stopped", "outstanding_segments", json!(1)),
        ("acquisition-stopped", "frame_triggers_stopped", Value::Null),
        ("tuning-restarting", "next_acquisition_index", json!(3)),
        (
            "tuning-restarting",
            "acknowledgement_output",
            json!("unknown"),
        ),
        ("tuning-restarting", "frame_triggers_stopped", json!(false)),
        ("tuning-restarting", "outstanding_segments", json!(1)),
        ("configuration-applied", "configuration_revision", json!(0)),
        ("configuration-applied", "snapshot", json!("/a/other.toml")),
    ] {
        let mut lines = run.events.clone();
        lines.iter_mut().find(|line| line["event"] == name).unwrap()[field] = value;
        verify(&lines, None);
    }
    for name in ["capacity-released", "acquisition-stopped"] {
        let mut lines = run.events.clone();
        let index = lines.iter().position(|line| line["event"] == name).unwrap();
        lines.remove(index);
        verify(&lines, None);
    }
}

#[test]
fn only_the_last_release_before_unlock_has_to_report_zero() {
    let mut run = Recorder::new();
    run.open();
    for _ in 0..2 {
        run.accept();
        run.capture(true);
    }
    run.finish(None);
    assert_eq!(run.last("capacity-released")["outstanding_segments"], 1);
    run.finish(None);
    assert_eq!(run.last("capacity-released")["outstanding_segments"], 0);
    run.emit("tuning-unlocked", json!({"explicit_restarts": true}));
    let run = run.stop();
    verify(&run.events, Some(Outcome::Ok));

    let mut lines = run.events.clone();
    lines[run.place("capacity-released")]["outstanding_segments"] = json!(1);
    verify(&lines, None);
    lines.remove(run.place("tuning-unlocked"));
    verify(&lines, Some(Outcome::Ok));

    let mut lines = run.events.clone();
    lines.insert(
        run.place("tuning-unlocked") + 1,
        run.last("capacity-released"),
    );
    verify(&lines, None);
}

#[test]
fn a_new_startup_cannot_silently_change_settings_or_claim_a_revision_before_apply() {
    let run = tuned();
    for index in run.events.iter().enumerate().filter_map(|(i, event)| {
        (event["event"] == "startup" && event["acquisition_index"] != 1).then_some(i)
    }) {
        let mut lines = run.events.clone();
        lines[index]["resolved_configuration"]["camera1"]["gain_db"] = json!(3.0);
        verify(&lines, None);
        let mut lines = run.events.clone();
        lines[index]["configuration_revision"] = json!(2);
        verify(&lines, None);
    }
    let mut lines = run.events.clone();
    let applied = run.place("configuration-applied");
    lines.swap(applied, applied + 1);
    verify(&lines, None);
    let mut incomplete = unlocked();
    restart(&mut incomplete);
    incomplete.emit_settings([3, 5]);
    verify(&incomplete.end_closed().events, None);
}

#[test]
fn a_failed_open_has_no_startup_and_any_use_of_the_cameras_needs_a_stop() {
    for used in [false, true] {
        let mut run = unlocked();
        restart(&mut run);
        if used {
            run.emit("integrity-counters", json!({}));
        }
        run.emit("tuning-operation-failed", json!({}));
        if used {
            run.close(false);
        }
        let mut run = run.end_closed();
        verify(&run.events, Some(Outcome::Ok));
        let needed = if used {
            "acquisition-stopped"
        } else {
            "tuning-operation-failed"
        };
        run.events.remove(run.place(needed));
        verify(&run.events, None);
    }
}

fn recover_unlocked(run: &mut Recorder) {
    run.fail();
    run.restart();
    start(run);
    run.emit("recovery-history-ready", run.history());
    let mut complete = run.history();
    complete["trigger_eligible"] = json!(false);
    complete["trigger_gate_open"] = json!(false);
    run.emit("recovery-complete", complete);
}

#[test]
fn a_fault_during_tuning_needs_recovery_that_returns_disarmed() {
    let mut run = unlocked();
    recover_unlocked(&mut run);
    restart(&mut run);
    start(&mut run);
    run.emit("tuning-locked", run.history());
    let run = run.stop();
    verify(&run.events, Some(Outcome::Ok));
    let mut lines = run.events.clone();
    lines[run.place("recovery-complete")]["trigger_gate_open"] = json!(true);
    verify(&lines, None);
    let mut run = unlocked();
    run.emit_unnamed_fault();
    restart(&mut run);
    start(&mut run);
    run.emit("tuning-locked", run.history());
    verify(&run.stop().events, None);
}

#[test]
fn unlocked_requests_and_status_reports_must_stay_drained() {
    let mut run = applied();
    run.emit(
        "trigger-eligibility",
        json!({"eligible": false, "outstanding_segments": 0}),
    );
    let run = run.stop();
    verify(&run.events, Some(Outcome::Ok));
    for name in ["request", "trigger-eligibility", "publication-monitor"] {
        let mut lines = run.events.clone();
        let at = run.place(name);
        assert_eq!(lines[at]["outstanding_segments"], 0);
        lines[at]["outstanding_segments"] = json!(1);
        verify(&lines, None);
    }
    let mut lines = run.events.clone();
    lines[run.place("trigger-eligibility")]["eligible"] = json!(true);
    verify(&lines, None);
}

#[test]
fn unlocked_stops_cannot_claim_eligibility_or_outstanding_work() {
    let mut run = unlocked();
    recover_unlocked(&mut run);
    let run = run.stop();
    verify(&run.events, Some(Outcome::Ok));
    for (index, event) in run.events.iter().enumerate() {
        let acquisition = event["event"] == "acquisition-stopped";
        if acquisition || event["event"] == "recovery-acquisition-stopped" {
            assert_eq!(event["outstanding_segments"], 0);
            let mut lines = run.events.clone();
            lines[index]["outstanding_segments"] = json!(1);
            verify(&lines, None);
            if acquisition {
                let mut lines = run.events.clone();
                lines[index]["trigger_eligible"] = json!(true);
                verify(&lines, None);
            }
        }
    }
}

#[test]
fn unlocked_recovery_stays_drained_even_when_the_next_fault_arrives_first() {
    for concurrent in [false, true] {
        let mut run = unlocked();
        recover_unlocked(&mut run);
        if concurrent {
            let history = run.place("recovery-history-ready");
            recover_unlocked(&mut run);
            let fault = run.events.remove(run.place("integrity-fault"));
            run.events.insert(history, fault);
        }
        let run = run.stop();
        verify(&run.events, Some(Outcome::Ok));
        for name in ["recovery-history-ready", "recovery-complete"] {
            let mut lines = run.events.clone();
            let first = lines.iter_mut().find(|line| line["event"] == name).unwrap();
            first["outstanding_segments"] = json!(1);
            verify(&lines, None);
        }
    }
}

#[test]
fn a_locked_recovery_can_still_finish_a_writer_without_new_route_reports() {
    for explicit in [false, true] {
        let mut run = if explicit {
            let mut run = unlocked();
            restart(&mut run);
            start(&mut run);
            run.emit("tuning-locked", run.history());
            run
        } else {
            let mut run = Recorder::new();
            run.open();
            run
        };
        run.accept();
        run.capture(true);
        run.fail();
        run.restart();
        for name in ["acquisition-stopped", "recovery-acquisition-stopped"] {
            assert_eq!(run.last(name)["outstanding_segments"], 1);
        }
        run.emit_startup();
        run.events.last_mut().unwrap()["outstanding_segments"] = json!(1);
        let mut history = run.history();
        history["outstanding_segments"] = json!(1);
        run.emit("recovery-history-ready", history.clone());
        run.emit("recovery-complete", history);
        run.finish(None);
        verify(&run.stop().events, Some(Outcome::Ok));
    }
}

#[test]
fn recovery_cannot_skip_or_erase_hardware_and_route_confirmation_while_unlocked() {
    let mut run = applied();
    recover_unlocked(&mut run);
    let run = run.stop();
    verify(&run.events, Some(Outcome::Ok));
    // Acquisition 2 is the interrupted Apply, acquisition 3 the recovery.
    for acquisition in [2, 3] {
        for missing in [
            ["hardware-configuration", "acknowledgement-startup"].as_slice(),
            &["acknowledgement-startup"],
            &["hardware-configuration"],
        ] {
            let mut lines = run.events.clone();
            lines.retain(|line| {
                line["acquisition_index"] != acquisition
                    || !missing.contains(&line["event"].as_str().unwrap())
            });
            verify(&lines, None);
        }
    }
    let mut late = run.events.clone();
    late.swap(
        run.place("acknowledgement-startup"),
        run.place("recovery-history-ready"),
    );
    verify(&late, None);
}

#[test]
fn a_failed_lock_requires_another_restart_before_recording() {
    for before in [
        Some("hardware-configuration"),
        Some("acknowledgement-startup"),
        None,
    ] {
        for (action, retry, expected) in [
            ("lock", false, None),
            ("lock", true, Some(Outcome::Ok)),
            ("save", false, Some(Outcome::Ok)),
        ] {
            let mut run = applied();
            restart(&mut run);
            start(&mut run);
            run.emit("tuning-operation-failed", json!({"action": action}));
            if let Some(next) = before {
                run.move_before("tuning-operation-failed", next);
            }
            if retry {
                restart(&mut run);
                start(&mut run);
            }
            run.emit("tuning-locked", run.history());
            run.accept();
            verify(&run.stop().events, expected);
        }
    }
}

#[test]
fn an_apply_cannot_double_as_the_restart_for_lock() {
    // All acquisition numbers and revisions agree even when the start needed
    // to clear the history is omitted.
    let mut run = applied();
    run.emit("tuning-locked", run.history());
    run.accept();
    verify(&run.stop().events, None);
    verify(&applied().stop().events, Some(Outcome::Ok));
}

#[test]
fn a_lock_with_fresh_history_needs_an_explicit_restart() {
    for legacy_unlock in [false, true] {
        let mut run = Recorder::new();
        run.open();
        if legacy_unlock {
            run.emit("tuning-unlocked", json!({}));
        }
        run.emit("tuning-locked", run.history());
        run.accept();
        let mut run = run.stop();
        verify(&run.events, None);

        let lock = run.place("tuning-locked");
        run.events[lock]
            .as_object_mut()
            .unwrap()
            .remove("pre_trigger_frames");
        verify(&run.events, Some(Outcome::Ok));
    }
}

#[test]
fn explicit_lock_reports_the_full_fresh_window_even_when_it_is_empty() {
    let run = tuned();
    for count in [None, Some(0), Some(2), Some(4)] {
        let mut lines = run.events.clone();
        let lock = &mut lines[run.place("tuning-locked")];
        if let Some(count) = count {
            lock["pre_trigger_frames"] = json!(count);
        } else {
            lock.as_object_mut().unwrap().remove("pre_trigger_frames");
        }
        verify(&lines, None);
    }
    let mut run = unlocked();
    restart(&mut run);
    run.emit_settings([0, 5]);
    start(&mut run);
    restart(&mut run);
    start(&mut run);
    run.emit("tuning-locked", run.history());
    run.accept();
    verify(&run.stop().events, Some(Outcome::Ok));
}

#[test]
fn an_open_that_used_cameras_must_stop_before_restoring_settings() {
    for (used, stopped) in [(false, false), (true, false), (true, true)] {
        let restored = || {
            let mut run = unlocked();
            restart(&mut run);
            if used {
                run.emit("integrity-counters", json!({}));
            }
            run.emit("tuning-operation-failed", json!({"action": "apply"}));
            if stopped {
                restart(&mut run);
            }
            start(&mut run);
            run
        };
        let expected = (!used || stopped).then_some(Outcome::Ok);
        verify(&restored().stop().events, expected);

        // A restoration by itself leaves recording disabled, even if it
        // required a new acquisition and has a full window of images.
        let mut run = restored();
        run.emit("tuning-locked", run.history());
        run.accept();
        verify(&run.stop().events, None);

        let mut run = restored();
        restart(&mut run);
        start(&mut run);
        run.emit("tuning-locked", run.history());
        run.accept();
        verify(&run.stop().events, expected);
    }
}

#[test]
fn unrelated_failures_cannot_explain_why_the_camera_restart_never_finished() {
    for action in ["save", "export", "reload", "unknown"] {
        let mut run = unlocked();
        restart(&mut run);
        run.emit("tuning-operation-failed", json!({"action": action}));
        verify(&run.end_closed().events, None);
    }
}

#[test]
fn an_open_request_gate_while_tuning_is_a_contradiction_even_during_arming() {
    for state in ["arming", "hardware-ready", "tuning-draining"] {
        let mut run = applied();
        run.emit("lifecycle", json!({"state": "hardware-ready"}));
        let line = run.events.last_mut().unwrap();
        line["state"] = json!(state);
        line["request_gate"] = json!("open");
        verify(&run.stop().events, None);
    }
}

#[test]
fn an_explicit_acquisition_has_only_one_hardware_description() {
    let run = tuned();
    for after in [
        "hardware-configuration",
        "acknowledgement-startup",
        "tuning-locked",
    ] {
        let mut lines = run.events.clone();
        let mut duplicate = run.last("hardware-configuration");
        duplicate["cameras"]["SYN-LEFT"]["camera"]["sensor_readout_time_us"] = json!(981.0);
        lines.insert(run.place(after) + 1, duplicate);
        verify(&lines, None);
    }
    let mut legacy = Recorder::new();
    legacy.open();
    legacy.emit("hardware-configuration", json!({}));
    verify(&legacy.stop().events, Some(Outcome::Ok));
}
