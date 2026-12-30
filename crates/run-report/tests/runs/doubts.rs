//! Events that speak against a session or a recording, and those that do not.

use crate::run::*;
use cam_recorder_run_report::{Outcome, RequestState::*, RunReport};
use serde_json::{Value, json};
use std::fs;

const NO_COUNTERS: &str = "camera group does not expose transport counters";
pub const SECOND_NS: u64 = 1_000_000_000;

fn reason(report: &RunReport, request: usize) -> &str {
    report.requests()[request].reason.as_deref().unwrap_or("")
}

pub fn skipped(run: &mut Run, camera: &str, missing: u64) {
    run.event(
        "integrity-fault",
        json!({"kind": "skipped-frame-triggers", "reason": "fewer frames than Frame Triggers",
            "camera_id": camera, "generated_frame_triggers": 900 + missing, "delivered_frames": 900}),
    );
}

/// A long interval without corroboration, as in older logs.
pub fn correspondence(group: u64) -> Value {
    let time = group * 10_000_000;
    json!({"kind": "frame-trigger-correspondence", "reason": "different Frame Triggers",
        "frame_intervals_ns": {"SYN-A": 10_000_000, "SYN-C": 20_000_000},
        "frame_period_ns": 10_000_000, "frame_ids": {"SYN-A": group, "SYN-C": group},
        "frame_timestamps_ns": {"SYN-A": time + 1, "SYN-C": time + 10_000_001}})
}

pub fn corroborated(group: u64) -> Value {
    let mut fault = correspondence(group);
    fault["corroborated_skips"] = json!(["SYN-C"]);
    fault
}

pub fn transport(overflows: u64) -> Value {
    let mut after = no_faults();
    after["overflow_count"] = json!(overflows);
    json!({"kind": "transport", "reason": "transport fault evidence increased",
        "camera_id": "SYN-A", "increments": {"overflow_count": overflows},
        "before": no_faults(), "after": after})
}

pub fn timing(changes: &Value) -> Value {
    let mut timing = json!({"configured_rate_hz": 100.0, "observed_rate_hz": 100.0,
        "receive_rate_hz": null, "clock_source": "sdk-dma-transfer", "observed_frames": 70,
        "frame_id_gaps": 0, "nonmonotonic_timestamps": 0, "longest_interval_ns": 10_100_000,
        "drift_ns": 5, "segment_rate_hz": 99.5, "interval_stddev_ns": 812.5, "stall_count": 0,
        "drift_ppm": 0.05, "sustained_drift": false});
    change(&mut timing, changes);
    json!({"SYN-A": timing})
}

/// One valid recording in a session that ends well.
fn with_events(events: &[(&str, Value)]) -> RunReport {
    let mut run = Run::start();
    run.record("one", End::Valid);
    for (name, facts) in events {
        run.event(name, facts.clone());
    }
    run.stop();
    run.report()
}

fn stopped_with(event: &str, changes: &Value) -> RunReport {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.stop();
    let mut events = run.events.iter_mut();
    let last = events.rfind(|one| one["event"] == event).unwrap();
    change(last, changes);
    run.report()
}

#[test]
fn a_session_is_only_complete_if_it_stopped_as_it_should() {
    for (event, changes) in [
        (
            "shutdown-complete",
            json!({"acknowledgement_output": "unknown"}),
        ),
        (
            "shutdown-complete",
            json!({"acknowledgement_output": "not-opened"}),
        ),
        (
            "shutdown-complete",
            json!({"acknowledgement_output": "floating"}),
        ),
        (
            "shutdown-complete",
            json!({"frame_triggers_stopped": false}),
        ),
        ("shutdown-complete", json!({"frame_triggers_stopped": null})),
        ("shutdown-complete", json!({"outstanding_segments": 3})),
        (
            "acquisition-stopped",
            json!({"frame_triggers_stopped": false}),
        ),
        (
            "acquisition-stopped",
            json!({"frame_triggers_stopped": null}),
        ),
        ("acquisition-stopped", json!({"trigger_eligible": true})),
        (
            "acquisition-stopped",
            json!({"observed_counts": {"SYN-A": 500, "SYN-C": 499}}),
        ),
        (
            "acquisition-stopped",
            json!({"transport_counter_error": "read failed"}),
        ),
        ("acquisition-stopped", json!({"transport_counters": null})),
        (
            "acquisition-stopped",
            json!({"ready_frame_count_error": "read failed"}),
        ),
        ("acquisition-stopped", json!({"ready_frame_counts": null})),
    ] {
        let report = stopped_with(event, &changes);
        assert_eq!(report.outcome(), Outcome::Explained, "{event} {changes}");
        assert_eq!(states(&report), [("one", Valid)], "{event} {changes}");
        let shown = report.incidents().iter().any(|one| one.event == event);
        assert!(shown, "{event} {changes}");
    }
}

#[test]
fn every_event_that_is_not_known_to_be_harmless_counts() {
    let counters = |error: Value, unavailable: Value| {
        json!({"error": error, "unavailable": unavailable, "unavailable_reasons": {},
            "raw_diagnostics": {}})
    };
    let gpio = route(true, false)["details"].clone();
    for (event, facts) in [
        ("recovery-restarting-announced", json!({})),
        ("lifecycle", json!({"state": "frame-trigger-stop-failed"})),
        (
            "lifecycle",
            json!({"state": "armed", "request_gate": "ajar"}),
        ),
        (
            "shutdown-requested",
            json!({"reason": "runtime-log-failure"}),
        ),
        ("shutdown-requested", json!({"reason": "writer-failure"})),
        ("shutdown-requested", json!({"reason": "earthquake"})),
        (
            "failure",
            json!({"error_type": "io", "message": "synthetic"}),
        ),
        (
            "cleanup-failure",
            json!({"stage": "runtime-log", "error_type": "io", "message": "synthetic"}),
        ),
        (
            "boundary-unavailable",
            json!({"source": "keyboard", "stage": "capture-lock", "error_type": "timeout",
                "message": "synthetic"}),
        ),
        ("front-gpio-startup", gpio),
        (
            "camera-timing",
            json!({"cameras": timing(&json!({"nonmonotonic_timestamps": 1}))}),
        ),
        (
            "camera-timing",
            json!({"cameras": timing(&json!({"stall_count": 1}))}),
        ),
        (
            "camera-timing",
            json!({"cameras": timing(&json!({"sustained_drift": true}))}),
        ),
        (
            "integrity-counters",
            counters(json!("read failed"), json!({})),
        ),
        (
            "integrity-counters",
            counters(Value::Null, json!({"SYN-A": ["overflow_count"]})),
        ),
        ("lifecycle", json!({"state": "melting"})),
    ] {
        let report = with_events(&[(event, facts.clone())]);
        assert_eq!(report.outcome(), Outcome::Explained, "{event} {facts}");
        assert!(
            !report.has_errors(),
            "{event} {facts}: {:?}",
            report.errors()
        );
        assert!(report.text().contains(event), "{event} {facts}");
    }
    let mut run = Run::start();
    run.event("acknowledgement-startup", route(true, false));
    let route_event = run.events.pop().unwrap();
    run.events.insert(2, route_event);
    run.stop();
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Explained);
    assert!(report.text().contains("acknowledgement-startup"));

    // The session cannot go on like that.
    for (event, facts) in [
        ("acknowledgement-startup", route(false, true)),
        (
            "recovery-history-ready",
            json!({"pre_trigger_frames": 2, "outstanding_segments": 0}),
        ),
    ] {
        let report = with_events(&[(event, facts.clone())]);
        assert_eq!(states(&report), [("one", Doubtful)], "{event} {facts}");
        assert_eq!(report.outcome(), Outcome::Unknown, "{event} {facts}");
        assert!(report.has_errors(), "{event} {facts}");
        assert!(report.text().contains(event), "{event} {facts}");
    }
}

/// These events are about a recording, but they tell of the recorder.
#[test]
fn an_unusual_event_about_a_recording_counts() {
    let mut continued = handed_over(&json!(0), &json!(0));
    continued["frame_id_sources"] = json!({"SYN-A": "synthetic"});
    let drained = json!({"frame_ids_before": {}, "frame_id_sources": {},
        "transport_counters_before": null, "reason": "shutdown", "rearm_expected": false,
        "transport_counter_errors": {"before": NO_COUNTERS, "after": null}});
    let errors =
        |before, after| json!({"transport_counter_errors": {"before": before, "after": after}});
    let (failed, none) = (json!("read failed"), Value::Null);
    let (continuity, drain) = ("publication-continuity", "publication-drained");
    for (event, usual, changes, outcome) in [
        (continuity, &continued, json!({}), Outcome::Complete),
        (
            continuity,
            &continued,
            errors(&none, &json!(NO_COUNTERS)),
            Outcome::Complete,
        ),
        (
            continuity,
            &continued,
            json!({"recorder_state": "melting"}),
            Outcome::Explained,
        ),
        (
            continuity,
            &continued,
            errors(&failed, &none),
            Outcome::Explained,
        ),
        (
            continuity,
            &continued,
            errors(&none, &failed),
            Outcome::Explained,
        ),
        (
            continuity,
            &continued,
            json!({"transport_counters_before": null}),
            Outcome::Explained,
        ),
        (
            continuity,
            &continued,
            json!({"transport_counters_after": null}),
            Outcome::Explained,
        ),
        (drain, &drained, json!({}), Outcome::Complete),
        (
            drain,
            &drained,
            json!({"reason": "recovery"}),
            Outcome::Explained,
        ),
        (
            drain,
            &drained,
            json!({"reason": "tuning"}),
            Outcome::Complete,
        ),
        (
            drain,
            &drained,
            json!({"reason": "writer-failure"}),
            Outcome::Explained,
        ),
        (
            drain,
            &drained,
            json!({"reason": "earthquake"}),
            Outcome::Explained,
        ),
        (
            drain,
            &drained,
            json!({"rearm_expected": true}),
            Outcome::Explained,
        ),
        (
            "acknowledgement",
            &Value::Null,
            json!({"phase": "command-issued", "low_completed_ns": 0}),
            Outcome::Complete,
        ),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        if event == "acknowledgement" {
            // Each phase comes only once.
            let mut events = run.events.iter_mut();
            let of_phase = |one: &&mut Value| one["phase"] == changes["phase"];
            change(events.find(of_phase).unwrap(), &changes);
        } else {
            change(run.about("one", event, usual.clone()), &changes);
        }
        run.stop();
        let report = run.report();
        assert_eq!(states(&report), [("one", Valid)], "{event} {changes}");
        assert_eq!(
            report.outcome(),
            outcome,
            "{event} {changes}: {}",
            report.text()
        );
    }
    // The output can still be on.
    for changes in [json!({"phase": "stuck"}), json!({"low_completed_ns": 0})] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        let mut events = run.events.iter_mut();
        let completed = events.find(|one| one["phase"] == "completed");
        change(completed.unwrap(), &changes);
        run.stop();
        let report = run.report();
        assert_eq!(states(&report), [("one", Contradictory)], "{changes}");
        assert_eq!(report.outcome(), Outcome::Unknown, "{changes}");
    }
}

/// The recorder calls a recording invalid if its request was not acknowledged.
#[test]
fn a_failed_acknowledgement_contradicts_a_valid_recording() {
    for (key, value, told) in [
        ("failure", json!("no line"), "no line"),
        ("repeated_failure", json!(true), "no reason given"),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.stop();
        let mut events = run.events.iter_mut();
        let output = events.rfind(|one| one["event"] == "acknowledgement");
        output.unwrap()[key] = value;
        let report = run.report();
        assert_eq!(states(&report), [("one", Contradictory)], "{key}");
        let mut incidents = report.incidents().iter();
        assert!(incidents.any(|one| one.description == told), "{key}");
    }
}

/// The output only tells that a request was accepted if its route is sound.
#[test]
fn a_request_with_an_unusual_origin_or_route_counts() {
    for (changes, stored, outcome) in [
        (
            json!({"acknowledgement_route_startup": route(true, true)}),
            ("request_source", "keyboard", true),
            Outcome::Complete,
        ),
        (
            json!({"acknowledgement_route_startup": route(false, true)}),
            ("request_source", "keyboard", false),
            Outcome::Explained,
        ),
        (
            json!({"acknowledgement_route_startup": null}),
            ("acknowledgement_route_startup_json", "", false),
            Outcome::Explained,
        ),
        (
            json!({"source": "telepathy"}),
            ("request_source", "telepathy", true),
            Outcome::Explained,
        ),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.stop();
        let content = fs::read(run.file("one.h5")).unwrap();
        let content = changed(&content, |video| {
            let recording = video.group("recording").unwrap();
            let trigger = recording.group("recording_trigger").unwrap();
            let (name, value, validated) = stored;
            text(&trigger, name, value);
            boolean(
                &trigger,
                "acknowledgement_route_startup_validated",
                validated,
            );
        });
        run.write("one.h5", &content);
        let mut events = run.events.iter_mut();
        change(
            events.find(|one| one["event"] == "request").unwrap(),
            &changes,
        );
        let report = run.report();
        assert_eq!(states(&report), [("one", Valid)], "{changes}");
        assert_eq!(report.outcome(), outcome, "{changes}");
    }
    for changes in [
        json!({"source": "telepathy"}),
        json!({"rejection_limit": "patience"}),
    ] {
        let mut run = Run::start();
        run.reject("writer_busy");
        change(run.events.last_mut().unwrap(), &changes);
        run.stop();
        assert_eq!(run.report().outcome(), Outcome::Explained, "{changes}");
    }
}

/// A false alarm costs trust in the others.
#[test]
fn a_sound_session_raises_no_doubt() {
    let lifecycle = |state| ("lifecycle", json!({"state": state, "request_gate": null}));
    let followers = [
        "frame_trigger_missed_count",
        "missing_camera_response_count",
    ];
    let reasons = json!({followers[0]: FOLLOWS, followers[1]: FOLLOWS});
    let report = with_events(&[
        lifecycle("arming"),
        lifecycle("hardware-ready"),
        lifecycle("armed"),
        lifecycle("capturing_post"),
        lifecycle("writer_busy"),
        lifecycle("tuning-draining"),
        (
            "trigger-eligibility",
            json!({"eligible": true, "outstanding_segments": 0}),
        ),
        ("camera-timing", json!({"cameras": timing(&json!({}))})),
        (
            "integrity-counters",
            json!({"error": null, "unavailable": {"SYN-A": [], "SYN-C": followers},
                "unavailable_reasons": {"SYN-C": reasons}, "raw_diagnostics": {}}),
        ),
        (
            "integrity-counters",
            json!({"error": NO_COUNTERS, "unavailable": {"SYN-A": ["overflow_count"], "SYN-C": []},
                "unavailable_reasons": {}, "raw_diagnostics": {}}),
        ),
        ("preview-failure", json!({"message": "no browser"})),
        ("notice", json!({"message": "link errors increased"})),
        ("tuning-unlocked", json!({})),
        (
            "tuning-operation-failed",
            json!({"operation": "7", "action": "apply", "message": "too large"}),
        ),
        (
            "tuning-locked",
            json!({"recording_capacity": 2, "outstanding_segments": 0}),
        ),
        ("shutdown-requested", json!({"reason": "ctrl-c"})),
        ("shutdown-requested", json!({"reason": "sigterm"})),
        ("shutdown-requested", json!({"reason": "sighup"})),
        ("shutdown-requested", json!({"reason": "terminal-closed"})),
        lifecycle("frame-triggers-stopped"),
    ]);
    assert_eq!(report.outcome(), Outcome::Complete, "{}", report.text());
    assert!(report.text().contains("link errors increased"));

    let nothing = json!({"transport_counters": null, "transport_counter_error": NO_COUNTERS,
        "ready_frame_counts": null, "preview_failure_message": "no browser",
        "ready_frame_count_error": "camera group does not expose SDK-ready frame counts"});
    let report = stopped_with("acquisition-stopped", &nothing);
    assert_eq!(report.outcome(), Outcome::Complete, "{}", report.text());

    let mut run = Run::start();
    for reason in [
        "not_armed",
        "capturing_post",
        "writer_busy",
        "trigger-boundary-processing",
        "acknowledgement-output-busy",
        "shutting-down",
        "tuning",
    ] {
        run.reject(reason);
    }
    run.stop();
    assert_eq!(run.report().outcome(), Outcome::Complete);
}

#[test]
fn a_session_that_never_opened_a_camera_is_only_complete_without_a_failure() {
    let mut run = Run::start();
    // The settings are saved before the cameras are opened.
    run.events.truncate(1);
    run.shut_down();
    let nothing = json!({"acknowledgement_output": "not-opened", "frame_triggers_stopped": null});
    change(run.events.last_mut().unwrap(), &nothing);
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Complete);
    assert_eq!(
        report.warnings(),
        ["The session ended before it used the settings in effective-session.toml"]
    );
    for (key, value) in [
        ("outstanding_segments", json!(1)),
        ("frame_triggers_stopped", json!(false)),
    ] {
        let end = run.events.last_mut().unwrap();
        let before = std::mem::replace(&mut end[key], value);
        assert_eq!(run.report().outcome(), Outcome::Explained, "{key}");
        run.events.last_mut().unwrap()[key] = before;
    }
}

#[test]
fn a_usual_rejection_with_an_error_counts() {
    let mut run = Run::start();
    run.reject("writer_busy");
    run.stop();
    assert_eq!(run.report().outcome(), Outcome::Complete);
    let rejection = run.events.iter_mut().find(|one| one["event"] == "request");
    rejection.unwrap()["error"] = json!("disk I/O failed");
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Explained);
    assert!(report.text().contains("disk I/O failed"));
}

/// It is no fault of the recording, but the operator should know.
#[test]
fn a_failed_preview_is_shown() {
    let mut run = Run::start();
    let stopped = run.stop_acquisition();
    stopped["preview_failure_message"] = json!("no browser");
    run.shut_down();
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Complete);
    assert!(report.text().contains("the preview failed: no browser"));
}

#[test]
fn a_rejection_for_a_technical_reason_counts() {
    for reason in [
        "trigger-boundary-unavailable",
        "recording-filename-unavailable",
        "full-moon",
    ] {
        let mut run = Run::start();
        run.reject(reason);
        run.stop();
        let report = run.report();
        assert_eq!(report.outcome(), Outcome::Explained, "{reason}");
        assert!(
            report
                .incidents()
                .iter()
                .next()
                .unwrap()
                .description
                .contains(reason)
        );
    }
}

#[test]
fn an_acquisition_without_an_end_keeps_a_run_from_being_complete() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.shut_down();
    let report = run.report();
    assert_eq!(states(&report), [("one", Doubtful)]);
    assert_eq!(report.outcome(), Outcome::Unknown);

    // A session that failed can end anywhere.
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.event("failure", json!({"error_type": "io", "message": "the end"}));
    run.shut_down();
    let report = run.report();
    assert_eq!(states(&report), [("one", Valid)]);
    assert_eq!(report.outcome(), Outcome::Explained);
    let sentence = "The session was no success: the session ended with an error: the end";
    assert_eq!(report.warnings()[0], sentence);
}

#[test]
fn a_new_start_of_the_cameras_without_a_fault_counts() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.recover();
    run.record("two", End::Valid);
    run.stop();
    let report = run.report();
    assert_eq!(states(&report), [("one", Valid), ("two", Valid)]);
    assert_eq!(report.outcome(), Outcome::Explained);
}

/// Every fault has a line of its own when it is found. If only a summary has
/// it, nobody knows when that was.
#[test]
fn a_fault_that_only_a_summary_tells_of_makes_recordings_doubtful() {
    let told = acquisition_error();
    let mut other = told.clone();
    other["error_type"] = json!("RuntimeError");
    let episode = json!({"fault": told, "episode_attempts": 1, "elapsed_ns": 5,
        "message": "synthetic", "reason": "ctrl-c"});
    for name in [
        "recovery-started",
        "recovery-retry",
        "recovery-complete",
        "recovery-cancelled",
        "recovery-failed",
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event("integrity-fault", told.clone());
        match name {
            "recovery-started" | "recovery-complete" => run.recover(),
            "recovery-retry" => {
                run.recover();
                let is_start = |event: &Value| event["event"] == "startup";
                let start = run.events.iter().rposition(is_start).unwrap();
                run.event(name, episode.clone());
                let mut retry = run.events.pop().unwrap();
                retry["monotonic_ns"] = run.events[start]["monotonic_ns"].clone();
                run.events.insert(start, retry);
            }
            _ => {
                run.event(name, episode.clone());
            }
        }
        run.stop();
        let report = run.report();
        assert_eq!(states(&report), [("one", Valid)], "{name}");
        assert_eq!(report.outcome(), Outcome::Explained, "{name}");

        let mut events = run.events.iter_mut();
        let summary = events.find(|event| event["event"] == name).unwrap();
        summary["fault"] = other.clone();
        let report = run.report();
        assert_eq!(states(&report), [("one", Doubtful)], "{name}");
        assert!(reason(&report, 0).contains("no line of its own"), "{name}");
    }
    let report = stopped_with("acquisition-stopped", &json!({"integrity_faults": [told]}));
    assert_eq!(states(&report), [("one", Doubtful)]);
    let shown = report.incidents().iter().next().unwrap();
    assert_eq!(shown.kind.as_deref(), Some("acquisition-error"));

    // The line of its own is about another acquisition.
    let mut run = Run::start();
    run.event("integrity-fault", told.clone());
    run.recover();
    run.record("one", End::Valid);
    run.stop_acquisition()["integrity_faults"] = json!([told]);
    run.shut_down();
    assert_eq!(states(&run.report()), [("one", Doubtful)]);
}

#[test]
fn a_new_start_names_what_went_wrong_when_the_cameras_stopped() {
    let mut run = Run::start();
    let facts = json!({"acknowledgement_output": "unknown", "frame_triggers_stopped": false,
        "outstanding_segments": 1});
    run.event("recovery-acquisition-stopped", facts);
    run.stop();
    let report = run.report();
    assert_eq!(
        report.incidents().iter().next().unwrap().description,
        "the acknowledgement output is unknown, the Frame Triggers did not stop for certain"
    );
}

/// The frame numbers in the file continue, so the file itself looks valid.
#[test]
fn a_skipped_frame_trigger_makes_the_recordings_of_its_acquisition_doubtful() {
    let mut run = Run::start();
    run.record("before", End::Valid);
    skipped(&mut run, "SYN-C", 1);
    run.recover();
    run.record("after", End::Valid);
    run.stop();
    let report = run.report();
    assert_eq!(states(&report), [("before", Doubtful), ("after", Valid)]);
    assert_eq!(report.outcome(), Outcome::Doubtful);
    assert!(
        reason(&report, 0).starts_with("camera SYN-C skipped 1 Frame Trigger in acquisition 1, as")
    );
    // The files call themselves valid, so somebody has to look.
    assert!(report.has_errors());
    let text = report.text();
    let sentences = "\n  Outcome: doubtful - a fault in the log can concern recordings that log and \
        files call valid\n  Doubtful recordings: camera SYN-C skipped Frame Triggers, so images of \
        different cameras with the same number may not be from the same moment\n  What to do: \
        check the doubtful recordings before you use them, and the link of camera SYN-C\n";
    assert!(text.contains(sentences), "{text}");
    assert!(text.contains("Faults of camera SYN-C: skipped-frame-triggers=1"));
    let runtime = &document(&report)["runtime"];
    assert_eq!(
        runtime["camera_faults"],
        json!({"SYN-C": {"skipped-frame-triggers": 1}})
    );
    assert_eq!(runtime["failures"][0]["camera_ids"], json!(["SYN-C"]));
}

/// A delayed transfer can take two periods without a missed pulse. The
/// count at shutdown could then be from before the recording.
#[test]
fn an_unexplained_interval_does_not_locate_a_later_skip_count() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    let mut fault = correspondence(41);
    fault["reason"] = json!("Late transfers do not establish which cameras skipped a pulse");
    run.event("integrity-fault", fault);
    skipped(&mut run, "SYN-C", 1);
    run.stop();
    let report = run.report();
    assert_eq!(states(&report), [("one", Doubtful)]);
    let first = report
        .incidents()
        .iter()
        .find(|incident| incident.event == "integrity-fault")
        .unwrap();
    assert!(first.cameras.is_empty(), "{}", report.text());
    assert!(!first.description.contains("came 1 Frame Trigger late"));
}

/// One skip with 4 ms extra delay at 200 Hz gives 14 ms between transfers.
/// Scale both times to the 100 Hz of this session.
#[test]
fn a_late_transfer_does_not_locate_a_second_skip() {
    for (count, state) in [(1, Valid), (2, Doubtful)] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        let mut fault = corroborated(41);
        fault["frame_intervals_ns"]["SYN-C"] = json!(28_000_000);
        fault["frame_timestamps_ns"]["SYN-C"] = json!(428_000_001);
        run.event("integrity-fault", fault);
        skipped(&mut run, "SYN-C", count);
        run.stop();
        assert_eq!(states(&run.report()), [("one", state)], "{count}");
    }
}

#[test]
fn incomplete_or_inconsistent_evidence_cannot_locate_a_skip() {
    for (field, value) in [
        ("corroborated_skips", json!([])),
        ("corroborated_skips", json!(["SYN-C", "SYN-C"])),
        ("corroborated_skips", json!(["SYN-A", "SYN-C"])),
        ("corroborated_skips", json!(["SYN-A"])),
        ("frame_ids", json!({"SYN-A": 41, "SYN-C": null})),
        ("frame_ids", json!({"SYN-A": 41, "SYN-C": 0})),
        ("frame_ids", json!({"SYN-A": 41, "SYN-C": 1})),
        ("frame_ids", json!({"SYN-A": 8, "SYN-C": 41})),
        ("frame_timestamps_ns", json!({"SYN-C": 420_000_001})),
        (
            "frame_intervals_ns",
            json!({"SYN-A": 20_000_000, "SYN-C": 20_000_000}),
        ),
        (
            "frame_intervals_ns",
            json!({"SYN-A": 10_000_000, "SYN-C": -1}),
        ),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        let mut fault = corroborated(41);
        fault[field] = value;
        run.event("integrity-fault", fault.clone());
        skipped(&mut run, "SYN-C", 1);
        run.stop();
        let report = run.report();
        assert_eq!(states(&report), [("one", Doubtful)], "{fault}");
        assert!(
            report.incidents().iter().next().unwrap().cameras.is_empty(),
            "{fault}"
        );
    }
}

/// A transfer delayed beyond the pairing monitor's model can mimic a
/// skip. The camera belongs in the timing incident either way.
#[test]
fn a_located_skip_without_a_count_is_only_a_timing_incident() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.event("integrity-fault", corroborated(41));
    run.stop();
    let report = run.report();
    assert_eq!(states(&report), [("one", Valid)]);
    let timing = report
        .incidents()
        .iter()
        .find(|incident| incident.event == "integrity-fault")
        .unwrap();
    assert_eq!(timing.cameras, ["SYN-C"]);
    assert!(
        !report.text().contains("skipped Frame Triggers"),
        "{}",
        report.text()
    );
}

/// The pulse comparison and transfer times show which recording has the gap.
#[test]
fn a_located_skip_does_not_affect_the_recordings_before_it() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.accept("two");
    run.about("two", "integrity-fault", corroborated(41));
    run.finish("two", End::Invalid);
    skipped(&mut run, "SYN-C", 1);
    run.stop();
    let report = run.report();
    assert_eq!(states(&report), [("one", Valid), ("two", Invalid)]);
    assert_eq!(report.outcome(), Outcome::Explained);
    // The next session would have the same trouble.
    let text = report.text();
    let sentence = "\n  What to do: check the link of camera SYN-C, which skipped Frame Triggers\n";
    assert!(text.contains(sentence), "{text}");
    assert!(!text.contains("oubtful recordings"), "{text}");
}

/// After a skip all groups are shifted until the cameras start again. The
/// recorder accepts no request then.
#[test]
fn no_recording_after_a_fault_is_valid_until_the_cameras_start_again() {
    let lost = json!({"phase": "observed", "camera_id": "SYN-A", "frame_id": 7,
        "timestamp_ns": null, "status": "dropped", "source": "framegrabber_sdk",
        "error_code": null, "error_description": null});
    for (event, facts) in [
        ("integrity-fault", correspondence(41)),
        ("frame-loss", lost),
    ] {
        let mut run = Run::start();
        run.record("before", End::Valid);
        run.event(event, facts);
        run.record("after", End::Valid);
        run.recover();
        run.record("restarted", End::Valid);
        run.stop();
        let report = run.report();
        assert_eq!(
            states(&report),
            [
                ("before", Valid),
                ("after", Contradictory),
                ("restarted", Valid)
            ],
            "{event}"
        );
        assert_eq!(report.outcome(), Outcome::Unknown);
    }
    let mut run = Run::start();
    run.record("before", End::Valid);
    run.accept("during");
    run.about("during", "integrity-fault", correspondence(41));
    run.finish("during", End::Valid);
    run.recover();
    run.stop();
    assert_eq!(
        states(&run.report()),
        [("before", Valid), ("during", Contradictory)]
    );
}

/// The summary of an episode can be about any acquisition before it.
#[test]
fn a_camera_that_only_a_summary_blames_is_named_too() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.recover();
    run.event(
        "recovery-complete",
        json!({"fault": transport(2), "episode_attempts": 1, "elapsed_ns": 5,
            "pre_trigger_frames": 2, "outstanding_segments": 0, "trigger_gate_open": true,
            "trigger_eligible": true}),
    );
    run.stop();
    let report = run.report();
    assert_eq!(states(&report), [("one", Doubtful)]);
    let text = report.text();
    assert!(text.contains("and the link of camera SYN-A\n"), "{text}");
}

#[test]
fn a_recording_that_a_fault_names_is_not_valid() {
    for with_count in [false, true] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.about("one", "integrity-fault", correspondence(41));
        if with_count {
            skipped(&mut run, "SYN-C", 1);
        }
        run.stop();
        let report = run.report();
        assert_eq!(states(&report), [("one", Contradictory)]);
        assert!(reason(&report, 0).contains("contradicts what is known about the validity"));
        assert_eq!(report.outcome(), Outcome::Unknown);
    }
}

#[test]
fn a_skip_that_is_located_later_does_not_explain_an_earlier_count() {
    for (located_first, state) in [(true, Valid), (false, Doubtful)] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        if located_first {
            run.event("integrity-fault", corroborated(41));
        }
        skipped(&mut run, "SYN-C", 1);
        if !located_first {
            run.event("integrity-fault", corroborated(41));
        }
        run.stop();
        assert_eq!(states(&run.report()), [("one", state)]);
    }
}

/// A located skip has an image after it and nine settling groups before
/// it at 100 Hz, even when the first delivery number is zero.
/// There is only one final pulse count, however often the log repeats it.
#[test]
fn a_located_skip_needs_possible_and_consistent_final_counts() {
    for (delivered, state) in [
        (&[900, 900][..], Valid),
        (&[0], Doubtful),
        (&[1], Doubtful),
        (&[9], Doubtful),
        (&[899], Doubtful),
        (&[900, 901], Doubtful),
        (&[901, 900], Doubtful),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event("integrity-fault", corroborated(41));
        for &frames in delivered {
            run.event(
                "integrity-fault",
                json!({"kind": "skipped-frame-triggers", "reason": "one skipped pulse",
                    "camera_id": "SYN-C", "generated_frame_triggers": frames + 1,
                    "delivered_frames": frames}),
            );
        }
        run.stop();
        let report = run.report();
        assert_eq!(states(&report), [("one", state)], "{delivered:?}");
        if state == Doubtful {
            assert!(
                !report.text().contains("camera SYN-C skipped"),
                "{}",
                report.text()
            );
        }
    }
}

#[test]
fn a_located_skip_can_follow_overlapping_windows() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.record("two", End::Valid);
    // Both windows could have used the same five groups. The log does
    // not give either window's first frame number.
    run.event("integrity-fault", corroborated(14));
    skipped(&mut run, "SYN-C", 1);
    run.stop();
    assert_eq!(states(&run.report()), [("one", Valid), ("two", Valid)]);
}

#[test]
fn a_located_skip_needs_enough_images_from_the_reference_camera() {
    for (observed, state) in [(5, Doubtful), (14, Doubtful), (15, Valid)] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event("integrity-fault", corroborated(41));
        skipped(&mut run, "SYN-C", 1);
        run.stop_acquisition()["observed_counts"] = json!({"SYN-A": observed, "SYN-C": 900});
        run.shut_down();
        assert_eq!(states(&run.report()), [("one", state)], "{observed}");
    }
}

#[test]
fn a_located_skip_cannot_have_later_numbers_than_the_final_images() {
    for (last_a, last_c, state) in [
        (940, 941, Doubtful),
        (941, 940, Doubtful),
        (941, 941, Valid),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event("integrity-fault", corroborated(941));
        skipped(&mut run, "SYN-C", 1);
        let stopped = run.stop_acquisition();
        stopped["frame_ids"] = json!({"SYN-A": last_a, "SYN-C": last_c});
        stopped["frame_id_sources"] = json!({"SYN-A": "sdk-dma-number", "SYN-C": "sdk-dma-number"});
        run.shut_down();
        assert_eq!(states(&run.report()), [("one", state)], "{last_a} {last_c}");
    }
}

/// With no losses, 900 images need at least numbers 0 through 899.
/// The first doubtful group must follow nine settling and five saved
/// groups, so at most 885 more numbers can follow its number 41.
#[test]
fn the_final_dma_numbers_must_allow_the_observed_images_on_both_sides_of_a_skip() {
    for (last_a, last_c, state) in [
        (899, 899, Valid),
        (926, 926, Valid),
        (899, 926, Doubtful),
        (926, 899, Doubtful),
        (41, 41, Doubtful),
        (898, 899, Doubtful),
        (899, 898, Doubtful),
        (940, 940, Doubtful),
        (927, 926, Doubtful),
        (926, 927, Doubtful),
        (u64::MAX, u64::MAX, Doubtful),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event("integrity-fault", corroborated(41));
        skipped(&mut run, "SYN-C", 1);
        let stopped = run.stop_acquisition();
        stopped["frame_ids"] = json!({"SYN-A": last_a, "SYN-C": last_c});
        stopped["frame_id_sources"] = json!({"SYN-A": "sdk-dma-number", "SYN-C": "sdk-dma-number"});
        run.shut_down();
        let report = run.report();
        assert_eq!(states(&report), [("one", state)], "{last_a} {last_c}");
        if state == Doubtful {
            assert!(
                !report.text().contains("camera SYN-C skipped"),
                "{}",
                report.text()
            );
        }
    }
}

#[test]
fn different_initial_dma_numbers_can_locate_the_same_group() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    let mut fault = corroborated(41);
    fault["frame_ids"]["SYN-C"] = json!(68);
    run.event("integrity-fault", fault);
    skipped(&mut run, "SYN-C", 1);
    let stopped = run.stop_acquisition();
    stopped["frame_ids"] = json!({"SYN-A": 899, "SYN-C": 926});
    stopped["frame_id_sources"] = json!({"SYN-A": "sdk-dma-number", "SYN-C": "sdk-dma-number"});
    run.shut_down();
    assert_eq!(states(&run.report()), [("one", Valid)]);
}

#[test]
fn the_common_position_must_fit_the_count_even_without_the_last_observation() {
    for (delivered, state) in [(15, Doubtful), (16, Valid)] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event("integrity-fault", corroborated(41));
        run.event(
            "integrity-fault",
            json!({"kind": "skipped-frame-triggers", "reason": "one skipped pulse",
                "camera_id": "SYN-C", "generated_frame_triggers": delivered + 1,
                "delivered_frames": delivered}),
        );
        let stopped = run.stop_acquisition();
        stopped["frame_ids"] = json!({"SYN-A": 41});
        stopped["frame_id_sources"] = json!({"SYN-A": "sdk-dma-number"});
        stopped["observed_counts"] = json!({"SYN-A": 16});
        run.shut_down();
        assert_eq!(states(&run.report()), [("one", state)], "{delivered}");
    }
}

#[test]
fn an_observation_loss_cannot_increase_the_final_delivery_count() {
    for (last_a, last_c, state) in [(926, 927, Doubtful), (927, 926, Valid)] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event("integrity-fault", corroborated(41));
        run.event("integrity-fault", acquisition_error());
        skipped(&mut run, "SYN-C", 1);
        let stopped = run.stop_acquisition();
        stopped["frame_ids"] = json!({"SYN-A": last_a, "SYN-C": last_c});
        stopped["frame_id_sources"] = json!({"SYN-A": "sdk-dma-number", "SYN-C": "sdk-dma-number"});
        stopped["observation_losses"] = json!(1);
        run.shut_down();
        assert_eq!(states(&run.report()), [("one", state)], "{last_a} {last_c}");
    }
}

#[test]
fn the_only_observation_loss_cannot_account_for_another_cameras_missing_number() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.event("integrity-fault", corroborated(41));
    run.event(
        "frame-loss",
        json!({"phase": "observed", "camera_id": "SYN-A", "frame_id": 650,
        "timestamp_ns": null, "status": "dropped", "source": "framegrabber_sdk",
        "error_code": null, "error_description": null}),
    );
    skipped(&mut run, "SYN-C", 1);
    let stopped = run.stop_acquisition();
    stopped["frame_ids"] = json!({"SYN-A": 899, "SYN-C": 898});
    stopped["frame_id_sources"] = json!({"SYN-A": "sdk-dma-number", "SYN-C": "sdk-dma-number"});
    stopped["observation_losses"] = json!(1);
    run.shut_down();
    assert_eq!(states(&run.report()), [("one", Doubtful)]);
}

#[test]
fn a_repeated_stop_cannot_erase_or_change_final_camera_numbers() {
    for (first, last, state) in [
        (927, None, Doubtful),
        (926, None, Valid),
        (926, Some(926), Valid),
        (926, Some(925), Doubtful),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event("integrity-fault", corroborated(41));
        skipped(&mut run, "SYN-C", 1);
        for id in [Some(first), last] {
            let stopped = run.stop_acquisition();
            if let Some(id) = id {
                stopped["frame_ids"] = json!({"SYN-A": id, "SYN-C": id});
                stopped["frame_id_sources"] =
                    json!({"SYN-A": "sdk-dma-number", "SYN-C": "sdk-dma-number"});
            }
        }
        run.shut_down();
        assert_eq!(states(&run.report()), [("one", state)], "{first} {last:?}");
    }
}

#[test]
fn only_an_unnumbered_failure_can_explain_an_extra_observation() {
    for (camera, ids, also_fault, state) in [
        ("SYN-A", vec![Some(650), Some(651)], false, Doubtful),
        ("SYN-A", vec![], true, Doubtful),
        ("SYN-C", vec![Some(650)], false, Doubtful),
        ("SYN-C", vec![None], false, Valid),
        ("SYN-C", vec![None], true, Valid),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event("integrity-fault", corroborated(41));
        if also_fault {
            run.event("integrity-fault", json!({"kind":"failed-observation","reason":"damaged",
                "camera_id":camera,"previous_frame_id":649,"frame_id":ids.first().copied().unwrap_or(Some(650)),
                "source":"framegrabber_sdk","frame_id_source":"sdk-dma-number","status":"corrupt",
                "error_code":null,"error_description":null}));
        }
        for id in &ids {
            run.event(
                "frame-loss",
                json!({"phase":"observed","camera_id":camera,"frame_id":id,
                "timestamp_ns":null,"status":"corrupt","source":"framegrabber_sdk",
                "error_code":null,"error_description":null}),
            );
        }
        skipped(&mut run, "SYN-C", 1);
        let stopped = run.stop_acquisition();
        stopped["frame_ids"] = json!({"SYN-A": 899, "SYN-C": 898});
        stopped["frame_id_sources"] = json!({"SYN-A": "sdk-dma-number", "SYN-C": "sdk-dma-number"});
        stopped["observation_losses"] = json!(ids.len().max(1));
        run.shut_down();
        assert_eq!(
            states(&run.report()),
            [("one", state)],
            "{camera} {ids:?} {also_fault}"
        );
    }
}

#[test]
fn two_reports_of_one_image_loss_have_to_agree_on_the_number() {
    for (fault_id, observed_id, budget, state) in [
        (650, 651, 2, Doubtful),
        (650, 650, 1, Doubtful),
        (650, 650, 2, Valid),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event("integrity-fault", corroborated(41));
        run.event(
            "integrity-fault",
            json!({"kind":"failed-observation","reason":"damaged",
            "camera_id":"SYN-A","previous_frame_id":649,"frame_id":fault_id,
            "source":"framegrabber_sdk","frame_id_source":"sdk-dma-number","status":"corrupt",
            "error_code":null,"error_description":null}),
        );
        run.event(
            "frame-loss",
            json!({"phase":"observed","camera_id":"SYN-A","frame_id":observed_id,
            "timestamp_ns":null,"status":"corrupt","source":"framegrabber_sdk",
            "error_code":null,"error_description":null}),
        );
        skipped(&mut run, "SYN-C", 1);
        let stopped = run.stop_acquisition();
        stopped["frame_ids"] = json!({"SYN-A": 899, "SYN-C": 898});
        stopped["frame_id_sources"] = json!({"SYN-A": "sdk-dma-number", "SYN-C": "sdk-dma-number"});
        stopped["observation_losses"] = json!(budget);
        run.shut_down();
        assert_eq!(
            states(&run.report()),
            [("one", state)],
            "{fault_id} {observed_id} {budget}"
        );
    }
}

#[test]
fn a_forward_number_gap_accounts_for_the_missing_image() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.event("integrity-fault", corroborated(41));
    run.event(
        "integrity-fault",
        json!({"kind":"delivery-id-discontinuity","reason":"skipped a number",
        "camera_id":"SYN-A","previous_frame_id":650,"frame_id":652,
        "source":"framegrabber_sdk","frame_id_source":"sdk-dma-number","status":"accepted",
        "error_code":null,"error_description":null}),
    );
    skipped(&mut run, "SYN-C", 1);
    let stopped = run.stop_acquisition();
    stopped["frame_ids"] = json!({"SYN-A": 927, "SYN-C": 926});
    stopped["frame_id_sources"] = json!({"SYN-A": "sdk-dma-number", "SYN-C": "sdk-dma-number"});
    stopped["observation_losses"] = json!(1);
    run.shut_down();
    assert_eq!(states(&run.report()), [("one", Valid)]);
}

#[test]
fn a_drop_consumes_a_delivery_without_an_observation() {
    for (number, observed, last, fault, state) in [
        (Some(650), 900, 899, false, Doubtful),
        (Some(650), 899, 899, false, Valid),
        (None, 900, 898, false, Doubtful),
        (None, 899, 898, false, Valid),
        (None, 900, 898, true, Doubtful),
        (None, 899, 898, true, Valid),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event("integrity-fault", corroborated(41));
        if fault {
            run.event(
                "integrity-fault",
                json!({"kind":"failed-observation","reason":"unseen loss",
                "camera_id":"SYN-C","previous_frame_id":last,"frame_id":null,
                "source":"framegrabber_sdk","frame_id_source":"sdk-dma-number","status":"dropped",
                "error_code":null,"error_description":null}),
            );
        }
        run.event(
            "frame-loss",
            json!({"phase":"observed","camera_id":"SYN-C","frame_id":number,
            "timestamp_ns":null,"status":"dropped","source":"framegrabber_sdk",
            "error_code":null,"error_description":null}),
        );
        skipped(&mut run, "SYN-C", 1);
        let stopped = run.stop_acquisition();
        stopped["frame_ids"] = json!({"SYN-A": 899, "SYN-C": last});
        stopped["frame_id_sources"] = json!({"SYN-A": "sdk-dma-number", "SYN-C": "sdk-dma-number"});
        stopped["observed_counts"]["SYN-C"] = json!(observed);
        stopped["observation_losses"] = json!(1);
        run.shut_down();
        assert_eq!(
            states(&run.report()),
            [("one", state)],
            "{number:?} {observed} {fault}"
        );
    }
}

/// Nine settling groups and a valid five-frame window precede this
/// fault. Its first possible delivery number is 14 when numbering from zero.
#[test]
fn a_skip_after_settling_must_leave_room_for_the_prior_recording() {
    for (number, delivered, state) in [
        (9, 10, Doubtful),
        (13, 15, Doubtful),
        (14, 14, Doubtful),
        (14, 15, Valid),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event("integrity-fault", corroborated(number));
        run.event(
            "integrity-fault",
            json!({"kind": "skipped-frame-triggers", "reason": "one skipped pulse",
                "camera_id": "SYN-C", "generated_frame_triggers": delivered + 1,
                "delivered_frames": delivered}),
        );
        run.stop_acquisition()["observed_counts"] =
            json!({"SYN-A": delivered + 1, "SYN-C": delivered});
        run.shut_down();
        assert_eq!(
            states(&run.report()),
            [("one", state)],
            "{number} {delivered}"
        );
    }
}

#[test]
fn a_located_skip_needs_a_missing_image_in_the_shared_pulse_total() {
    for (observed, consistent) in [(900, true), (901, false)] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event("integrity-fault", corroborated(41));
        // Only A has a count. Its 901 pulses were sent to C too.
        skipped(&mut run, "SYN-A", 1);
        run.stop_acquisition()["observed_counts"] = json!({"SYN-A": 900, "SYN-C": observed});
        run.shut_down();
        let report = run.report();
        assert_eq!(states(&report), [("one", Doubtful)]);
        let text = report.text();
        assert!(
            text.contains("camera SYN-A delivered 900 frames for 901 Frame Triggers"),
            "{text}"
        );
        if consistent {
            assert!(
                text.contains("camera SYN-A skipped Frame Triggers"),
                "{text}"
            );
        } else {
            assert!(!text.contains("skipped Frame Triggers"), "{text}");
            assert!(!reason(&report, 0).contains("skipped 1"), "{text}");
        }
    }
}

#[test]
fn cameras_cannot_count_different_pulse_totals_in_one_acquisition() {
    for generated in [[901, 902], [902, 901]] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        for (camera, pulses) in ["SYN-A", "SYN-C"].into_iter().zip(generated) {
            run.event(
                "integrity-fault",
                json!({"kind": "skipped-frame-triggers", "reason": "one skipped pulse",
                    "camera_id": camera, "generated_frame_triggers": pulses,
                    "delivered_frames": pulses - 1}),
            );
        }
        run.stop();
        let report = run.report();
        assert_eq!(states(&report), [("one", Doubtful)]);
        assert!(
            !report.text().contains("skipped Frame Triggers"),
            "{}",
            report.text()
        );
        assert!(
            !reason(&report, 0).contains("skipped 1"),
            "{}",
            report.text()
        );
    }
}

/// Another camera or fewer skips than were counted explain nothing.
#[test]
fn a_count_needs_every_skip_of_its_camera() {
    for (camera, missing, state) in [
        ("SYN-C", 1, Valid),
        ("SYN-C", 2, Doubtful),
        ("SYN-A", 1, Doubtful),
        ("SYN-C", 0, Doubtful),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event("integrity-fault", corroborated(41));
        skipped(&mut run, camera, missing);
        run.stop();
        assert_eq!(
            states(&run.report()),
            [("one", state)],
            "{camera} {missing}"
        );
    }
}

#[test]
fn more_faults_than_can_be_compared_raise_doubt() {
    for (faults, state) in [(4096, Valid), (4097, Doubtful)] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        for group in 0..faults {
            run.event("integrity-fault", correspondence(group));
        }
        run.shut_down();
        assert_eq!(states(&run.report()), [("one", state)], "{faults}");
    }
}

/// It can be a skipped Frame Trigger in the words of a later version.
#[test]
fn a_fault_that_is_not_understood_makes_recordings_doubtful() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.event(
        "integrity-fault",
        json!({"kind": "skipped-frame-trigger3", "reason": "synthetic"}),
    );
    run.recover();
    run.record("two", End::Valid);
    run.stop();
    let report = run.report();
    assert_eq!(states(&report), [("one", Doubtful), ("two", Valid)]);
    assert!(reason(&report, 0).contains("skipped-frame-trigger3"));
    assert_eq!(report.outcome(), Outcome::Doubtful);

    let mut run = Run::start();
    run.record("one", End::Valid);
    skipped(&mut run, "SYN-C", 1);
    run.events.last_mut().unwrap()["delivered_frames"] = json!("many");
    let report = run.report();
    assert_eq!(states(&report), [("one", Doubtful)]);
    assert!(reason(&report, 0).contains("cannot be read"));
}

/// Reads the transport counters. The cameras lack the given counters.
pub fn read_counters(run: &mut Run, error: Value, missing: &[(&str, &str)]) {
    run.wait(SECOND_NS);
    let reading = run.read_counters();
    reading["error"] = error;
    for (camera, counter) in missing {
        let counters = reading["unavailable"][*camera].as_array_mut().unwrap();
        counters.push(json!(counter));
    }
}

// The last timestamp in the second camera of valid.h5.
const LAST_RECEIVED: u64 = 7_040_000_300;

fn counter_run() -> Run {
    let mut run = Run::start();
    run.wait(time_of("one").max(time_of("two")));
    run.accept("one");
    run.wait(LAST_RECEIVED);
    run
}

/// The standard fixture deliberately offsets the two host clocks. For
/// coverage, make a private copy with matching host receipts as written
/// by the recorder.
fn matching_receipts(run: &Run) {
    static FILE: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
        changed(&recording("valid.h5", "one", 0), |video| {
            for camera in ["Camera_1", "Camera_3"] {
                let observations = video.group(&format!("{camera}/observations")).unwrap();
                let times = observations
                    .dataset_writer("timestamp_ns")
                    .unwrap()
                    .read_raw::<i64>()
                    .unwrap();
                observations
                    .dataset_writer("received_timestamp_ns")
                    .unwrap()
                    .write_raw(&times)
                    .unwrap();
            }
        })
    });
    run.write("one.h5", &FILE);
}

fn overflow_reset() -> Value {
    let mut fault = transport(2);
    fault["before"]["overflow_count"] = json!(42);
    fault["increments"] = json!({});
    fault["unknown_increments"] = json!(["overflow_count"]);
    fault
}

/// Counter messages can reach the session after the window goes to its
/// writer. A report that detects a fault always follows that fault in the log.
#[test]
fn counter_coverage_includes_a_late_fresh_sample_before_the_fault() {
    for case in [
        "late fresh sample",
        "after completion",
        "missing camera",
        "faulting sample",
        "undated",
        "no receipt",
        "earlier than request",
        "later than completion",
        "after completion without second camera",
        "after completion before reset",
    ] {
        let mut run = counter_run();
        run.finish("one", End::Valid);
        matching_receipts(&run);
        let complete = run
            .events
            .iter_mut()
            .find(|e| e["event"] == "capture-complete")
            .unwrap();
        let logged = complete["monotonic_ns"].as_u64().unwrap();
        if case != "no receipt" {
            complete["last_received_ns"] = json!(match case {
                "earlier than request" => time_of("one"),
                "later than completion" => logged + 1,
                _ => LAST_RECEIVED,
            });
        }
        assert!(LAST_RECEIVED < logged - 1);
        if case == "faulting sample" {
            run.event("integrity-fault", transport(2));
        }
        let sample = run.read_counters();
        if case != "undated" {
            sample["sampled_at_ns"] = json!(match case {
                "late fresh sample" | "missing camera" | "faulting sample" => logged - 1,
                _ => logged + 1,
            });
        }
        assert!(sample["monotonic_ns"].as_u64().unwrap() > logged + 1);
        if matches!(
            case,
            "missing camera" | "after completion without second camera"
        ) {
            sample["unavailable"] = json!({"SYN-A": []});
        }
        if case != "faulting sample" {
            let fault = if case == "after completion before reset" {
                overflow_reset()
            } else {
                transport(2)
            };
            run.event("integrity-fault", fault);
        }
        run.stop();
        let report = run.report();
        let expected = if matches!(case, "late fresh sample" | "after completion") {
            Valid
        } else {
            Doubtful
        };
        assert_eq!(
            states(&report),
            [("one", expected)],
            "{case}: {}",
            report.text()
        );
    }
}

/// Only the earlier line can supply a baseline for a fault on the same turn.
#[test]
fn counter_coverage_on_the_same_turn_needs_a_prior_dated_report() {
    for case in [
        "covered",
        "equal to receipt",
        "equal to fault",
        "unconfigured camera",
        "no receipt",
        "undated",
        "missing counter",
        "other acquisition",
        "reset",
        "faulting sample",
        "backward fault sample",
    ] {
        let mut run = counter_run();
        run.finish("one", End::Valid);
        matching_receipts(&run);
        if case != "no receipt" {
            let capture = run
                .events
                .iter_mut()
                .find(|e| e["event"] == "capture-complete")
                .unwrap();
            capture["last_received_ns"] = json!(LAST_RECEIVED);
        }
        if case == "unconfigured camera" {
            // Only the two configured cameras have a fresh reading.
            let old = run.read_counters();
            old["sampled_at_ns"] = json!(LAST_RECEIVED - 1);
            old["unavailable"]["SYN-X"] = json!([]);
        }
        let sample = run.read_counters();
        let logged = sample["monotonic_ns"].as_u64().unwrap();
        if case != "undated" {
            sample["sampled_at_ns"] = json!(match case {
                "equal to receipt" => LAST_RECEIVED,
                "equal to fault" => logged,
                _ => LAST_RECEIVED + 1,
            });
        }
        match case {
            "missing counter" => sample["unavailable"]["SYN-C"] = json!(["overflow_count"]),
            "other acquisition" => sample["acquisition_index"] = json!(2),
            _ => {}
        }
        let fault = if case == "reset" {
            overflow_reset()
        } else {
            transport(2)
        };
        let rise = run.event("integrity-fault", fault);
        rise["monotonic_ns"] = json!(logged);
        if case == "unconfigured camera" {
            rise["camera_id"] = json!("SYN-X");
        }
        if case == "faulting sample" {
            let end = run.events.len();
            run.events.swap(end - 2, end - 1);
        } else if case == "backward fault sample" {
            run.read_counters()["sampled_at_ns"] = json!(LAST_RECEIVED);
        }
        run.stop();
        let report = run.report();
        let expected = if case == "covered" { Valid } else { Doubtful };
        assert_eq!(
            states(&report),
            [("one", expected)],
            "{case}: {}",
            report.text()
        );
        if case == "unconfigured camera" {
            assert!(
                report
                    .errors()
                    .iter()
                    .any(|error| error.contains("names camera SYN-X")),
                "{}",
                report.text()
            );
        }
    }
}

#[test]
fn counter_coverage_rejects_an_invalid_receipt_even_without_a_later_fault() {
    for received in [0, time_of("one") + 1, time_of("one") + 2, u64::MAX] {
        let mut run = counter_run();
        run.finish("one", End::Valid);
        matching_receipts(&run);
        let complete = run
            .events
            .iter_mut()
            .find(|e| e["event"] == "capture-complete")
            .unwrap();
        complete["last_received_ns"] = json!(received);
        run.stop();
        let report = run.report();
        assert_eq!(
            states(&report),
            [("one", Doubtful)],
            "{received}: {}",
            report.text()
        );
    }
}

/// Rule 7 lets the segment summary reach the log before capture-complete.
#[test]
fn counter_coverage_uses_the_receipt_even_if_the_summary_comes_first() {
    for (received, expected) in [
        (0, Doubtful),
        (LAST_RECEIVED - 1, Doubtful),
        (LAST_RECEIVED, Valid),
    ] {
        let mut run = counter_run();
        run.finish("one", End::Valid);
        matching_receipts(&run);
        let complete = run
            .events
            .iter()
            .position(|e| e["event"] == "capture-complete")
            .unwrap();
        let summary = run
            .events
            .iter()
            .position(|e| e["phase"] == "segment-summary")
            .unwrap();
        let first = run.events[complete]["monotonic_ns"].clone();
        let last = run.events[summary]["monotonic_ns"].clone();
        run.events.swap(complete, summary);
        run.events[complete]["monotonic_ns"] = first;
        run.events[summary]["monotonic_ns"] = last;
        run.events[summary]["last_received_ns"] = json!(received);
        if expected == Valid {
            run.read_counters()["sampled_at_ns"] = json!(LAST_RECEIVED + 1);
            run.event("integrity-fault", transport(2));
        }
        run.stop();
        let report = run.report();
        assert_eq!(
            states(&report),
            [("one", expected)],
            "{received}: {}",
            report.text()
        );
    }
}

/// A later recording with different evidence cannot let a search for the
/// last covered recording skip over the first doubtful one.
#[test]
fn counter_coverage_stops_at_the_first_mixed_receipt() {
    for dated_first in [true, false] {
        let mut run = Run::start();
        run.wait(LAST_RECEIVED);
        let names = if dated_first {
            ["one", "two"]
        } else {
            ["two", "one"]
        };
        for name in names {
            run.record(name, End::Valid);
            if name == "one" {
                matching_receipts(&run);
                let complete = run
                    .events
                    .iter_mut()
                    .rev()
                    .find(|e| e["event"] == "capture-complete")
                    .unwrap();
                complete["last_received_ns"] = json!(LAST_RECEIVED);
            }
        }
        run.record("three", End::Valid);
        let sample = run.read_counters();
        if dated_first {
            sample["sampled_at_ns"] = sample["monotonic_ns"].clone();
        }
        run.event("integrity-fault", transport(2));
        run.stop();
        let report = run.report();
        assert_eq!(
            states(&report),
            [(names[0], Valid), (names[1], Doubtful), ("three", Doubtful)],
            "dated first {dated_first}: {}",
            report.text()
        );
    }
}

/// The writer waits for the missing counter. The report that supplies it
/// can also reveal a rise of a different counter that was already covered.
#[test]
fn counter_coverage_waits_for_an_unrelated_counter_until_publication() {
    for case in [
        "other camera",
        "same camera",
        "also rose",
        "still missing",
        "no baseline",
        "too late",
        "tied at publication",
        "tied at fault with stale counter",
        "published after recovery",
        "new acquisition only",
    ] {
        let mut run = counter_run();
        if case != "no baseline" {
            let initial = run
                .events
                .iter_mut()
                .find(|e| e["event"] == "integrity-counters")
                .unwrap();
            initial["sampled_at_ns"] = initial["monotonic_ns"].clone();
        }
        run.finish("one", End::Valid);
        matching_receipts(&run);
        let capture = run
            .events
            .iter_mut()
            .find(|e| e["event"] == "capture-complete")
            .unwrap();
        capture["last_received_ns"] = json!(LAST_RECEIVED);
        let writer = run
            .events
            .iter()
            .position(|e| e["event"] == "writer-complete")
            .unwrap();
        let partial = run.read_counters();
        partial["sampled_at_ns"] = json!(LAST_RECEIVED + 1);
        let unread = if case == "same camera" {
            "SYN-A"
        } else {
            "SYN-C"
        };
        partial["unavailable"][unread] = json!(["overflow_count"]);
        run.event("integrity-fault", transport(2));
        if case == "also rose" {
            run.event("integrity-fault", transport(1))["camera_id"] = json!("SYN-C");
        }
        if !matches!(case, "too late" | "new acquisition only") {
            let fresh = run.read_counters();
            fresh["sampled_at_ns"] = json!(LAST_RECEIVED + 2);
            if case == "still missing" {
                fresh["unavailable"]["SYN-C"] = json!(["overflow_count"]);
            }
        }
        if matches!(case, "published after recovery" | "new acquisition only") {
            run.recover();
            for event in &mut run.events[writer..] {
                if matches!(
                    event["event"].as_str(),
                    Some("writer-complete" | "capacity-released")
                ) {
                    event["acquisition_index"] = json!(run.acquisition);
                } else if event.get("outstanding_segments").is_some() {
                    event["outstanding_segments"] = json!(1);
                }
            }
            run.read_counters();
        }
        // Move writer-complete and capacity-released after the reports,
        // keeping all the original event times in order.
        let queued = &mut run.events[writer..];
        let times: Vec<_> = queued
            .iter()
            .map(|event| event["monotonic_ns"].clone())
            .collect();
        queued.rotate_left(2);
        for (event, time) in queued.iter_mut().zip(times) {
            if event["event"] == "integrity-counters" && event["acquisition_index"] == 2 {
                event["sampled_at_ns"] = time.clone();
            }
            event["monotonic_ns"] = time;
        }
        if case == "tied at publication" {
            let time = queued[2]["monotonic_ns"].clone();
            assert_eq!(queued[3]["event"], "writer-complete");
            queued[3]["monotonic_ns"] = time;
        }
        if case == "tied at fault with stale counter" {
            let time = queued[0]["monotonic_ns"].clone();
            assert_eq!(queued[1]["event"], "integrity-fault");
            queued[1]["monotonic_ns"] = time;
        }
        if case == "too late" {
            run.read_counters()["sampled_at_ns"] = json!(LAST_RECEIVED + 2);
        }
        run.stop();
        let report = run.report();
        let expected = if matches!(case, "other camera" | "published after recovery") {
            Valid
        } else {
            Doubtful
        };
        assert_eq!(
            states(&report),
            [("one", expected)],
            "{case}: {}",
            report.text()
        );
    }
}

/// The snapshots of the second recording still show the reading from
/// before the last image of the first. Only the stop reveals the rise.
#[test]
fn counter_coverage_does_not_redate_a_cached_value_before_an_unexplained_rise() {
    let mut run = counter_run();
    run.finish("one", End::Valid);
    matching_receipts(&run);
    let first = run
        .events
        .iter_mut()
        .find(|e| e["event"] == "capture-complete")
        .unwrap();
    first["last_received_ns"] = json!(LAST_RECEIVED);
    run.read_counters()["sampled_at_ns"] = json!(LAST_RECEIVED - 1);
    run.record("two", End::Valid);
    run.about(
        "two",
        "publication-continuity",
        handed_over(&json!(0), &json!(0)),
    );
    run.stop_acquisition()["transport_counters"]["SYN-C"]["overflow_count"] = json!(1);
    run.shut_down();
    let report = run.report();
    assert_eq!(
        states(&report),
        [("one", Doubtful), ("two", Doubtful)],
        "{}",
        report.text()
    );
}

#[test]
fn counter_coverage_needs_dated_evidence_in_the_same_acquisition() {
    for case in [
        "covered",
        "legacy",
        "no receipt",
        "no sample",
        "equal",
        "stale",
        "future",
        "unread",
        "missing camera",
        "other acquisition",
        "reset",
        "early fault",
        "late stale sample",
        "backward before fault",
        "backward fault sample",
        "future fault sample",
        "delayed ordered fault sample",
        "only first camera covered",
        "conflicting file timestamps",
    ] {
        let mut run = counter_run();
        let sample = run.read_counters();
        let logged = sample["monotonic_ns"].as_u64().unwrap();
        let received = if case == "only first camera covered" {
            LAST_RECEIVED - 300
        } else {
            LAST_RECEIVED
        };
        if !matches!(case, "legacy" | "no sample") {
            sample["sampled_at_ns"] = json!(match case {
                "equal" => received,
                "stale" | "late stale sample" => received - 1,
                "future" => logged + 1,
                "only first camera covered" => LAST_RECEIVED - 1,
                _ => logged - 1,
            });
        }
        match case {
            "unread" => sample["unavailable"]["SYN-A"] = json!(["overflow_count"]),
            "missing camera" => sample["unavailable"] = json!({"SYN-A": []}),
            "other acquisition" => sample["acquisition_index"] = json!(2),
            _ => {}
        }
        run.finish("one", End::Valid);
        if case != "conflicting file timestamps" {
            matching_receipts(&run);
        }
        let completion = run
            .events
            .iter_mut()
            .find(|e| e["event"] == "capture-complete")
            .unwrap();
        if !matches!(case, "legacy" | "no receipt") {
            completion["last_received_ns"] = json!(received);
        }
        if case == "late stale sample" {
            run.read_counters()["sampled_at_ns"] = json!(received);
        }
        if case == "backward before fault" {
            run.read_counters()["sampled_at_ns"] = json!(logged - 2);
        }
        let fault = if case == "reset" {
            overflow_reset()
        } else {
            transport(2)
        };
        let line = run.event("integrity-fault", fault);
        if case == "early fault" {
            line["monotonic_ns"] = json!(received - 1);
        }
        // The fault precedes its own report in the log. Only the sample
        // timestamps have to follow each other, even across that fault.
        let fault_sample = match case {
            "backward fault sample" => Some(LAST_RECEIVED - 1),
            "future fault sample" => Some(u64::MAX),
            "delayed ordered fault sample" => Some(logged),
            _ => None,
        };
        if let Some(sampled) = fault_sample {
            run.read_counters()["sampled_at_ns"] = json!(sampled);
        }
        run.stop();
        let report = run.report();
        let expected = if matches!(case, "covered" | "delayed ordered fault sample") {
            Valid
        } else {
            Doubtful
        };
        assert_eq!(
            states(&report),
            [("one", expected)],
            "{case}: {}",
            report.text()
        );
    }
}

/// The recorder compares a counter with its last known value, however old that
/// is. A rise can be about every recording since then.
#[test]
fn a_transport_fault_affects_the_recordings_since_the_last_reading() {
    type Then = fn(&mut Run);
    let cases: [(&str, Then, _); 8] = [
        ("nothing", |_| {}, Doubtful),
        ("time", |run| run.wait(60 * SECOND_NS), Doubtful),
        (
            "failed readings",
            |run| {
                for _ in 0..5 {
                    read_counters(run, json!("read failed"), &[]);
                }
            },
            Doubtful,
        ),
        (
            "readings without this counter",
            |run| {
                for _ in 0..4 {
                    read_counters(run, Value::Null, &[("SYN-A", "overflow_count")]);
                }
            },
            Doubtful,
        ),
        (
            "a reading without another counter",
            |run| read_counters(run, Value::Null, &[("SYN-A", "period_limit_violations")]),
            Valid,
        ),
        (
            "a reading without the counter of another camera",
            |run| read_counters(run, Value::Null, &[("SYN-C", "overflow_count")]),
            Valid,
        ),
        (
            "a reading",
            |run| read_counters(run, Value::Null, &[]),
            Valid,
        ),
        (
            "a reading and then failed ones",
            |run| {
                read_counters(run, Value::Null, &[]);
                read_counters(run, json!("read failed"), &[]);
            },
            Valid,
        ),
    ];
    for (what, then, state) in cases {
        let mut run = Run::start();
        run.record("before", End::Valid);
        read_counters(&mut run, Value::Null, &[]);
        run.record("one", End::Valid);
        then(&mut run);
        run.event("integrity-fault", transport(2));
        // The recorder writes this line after what it found in the counters.
        read_counters(&mut run, Value::Null, &[]);
        run.recover();
        run.record("restarted", End::Valid);
        run.stop();
        let report = run.report();
        assert_eq!(
            states(&report),
            [("before", Valid), ("one", state), ("restarted", Valid)],
            "{what}"
        );
        if state == Doubtful {
            assert!(reason(&report, 1).contains("the transport counters were not read in between"));
        }
    }
    // The report that first reveals a dated sample follows its own fault.
    // Only dates from the same acquisition rule out the legacy comparison.
    for (dated_acquisition, expected) in [(None, Valid), (Some(1), Doubtful), (Some(2), Valid)] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        read_counters(&mut run, Value::Null, &[]);
        let fault = run.event("integrity-fault", transport(2));
        let at = fault["monotonic_ns"].as_u64().unwrap();
        let report = run.read_counters();
        if dated_acquisition == Some(1) {
            report["sampled_at_ns"] = json!(at - 1);
        }
        run.recover();
        let next = run.read_counters();
        if dated_acquisition == Some(2) {
            next["sampled_at_ns"] = next["monotonic_ns"].clone();
        }
        run.stop();
        let report = run.report();
        assert_eq!(
            states(&report),
            [("one", expected)],
            "{dated_acquisition:?}: {}",
            report.text()
        );
    }

    // Without any reading each recording of the acquisition can be affected.
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.record("two", End::Valid);
    run.event("integrity-fault", transport(2));
    run.stop();
    let report = run.report();
    assert_eq!(states(&report), [("one", Doubtful), ("two", Doubtful)]);
    // A new start clears the counters.
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.recover();
    run.event("integrity-fault", transport(2));
    run.stop();
    assert_eq!(states(&run.report()), [("one", Valid)]);
}

/// Several counters can rise at once. The one that was not read for the
/// longest time decides.
#[test]
fn the_oldest_reading_of_a_risen_counter_decides() {
    let mut run = Run::start();
    read_counters(&mut run, Value::Null, &[]);
    run.record("one", End::Valid);
    read_counters(
        &mut run,
        Value::Null,
        &[("SYN-A", "camera_frame_lost_count")],
    );
    run.record("two", End::Valid);
    let mut fault = transport(2);
    fault["increments"]["camera_frame_lost_count"] = json!(1);
    run.event("integrity-fault", fault);
    run.stop();
    let report = run.report();
    assert_eq!(states(&report), [("one", Doubtful), ("two", Doubtful)]);
}

/// Which camera to look at is known, also if something else is wrong.
#[test]
fn the_hint_to_the_camera_stays_next_to_a_contradiction() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    skipped(&mut run, "SYN-C", 1);
    run.recover();
    run.record("two", End::Valid);
    // Its only recording is marked as invalid, but its link needs a look too.
    run.recover();
    run.record("three", End::Invalid);
    skipped(&mut run, "SYN-A", 1);
    run.stop();
    run.remove("two.h5");
    let report = run.report();
    assert_eq!(
        states(&report),
        [("one", Doubtful), ("two", Missing), ("three", Invalid)]
    );
    assert_eq!(report.outcome(), Outcome::Inconsistent);
    let text = report.text();
    assert!(
        text.contains("Doubtful recordings: camera SYN-C skipped"),
        "{text}"
    );
    let sentence = "What to do: check the doubtful recordings before you use them, and the link \
                    of cameras SYN-A, SYN-C\n";
    assert!(text.contains(sentence), "{text}");
}

#[test]
fn a_doubt_without_a_skip_tells_what_to_do_too() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.event("integrity-fault", transport(2));
    run.recover();
    // Its fault does not concern a recording.
    run.event("integrity-fault", transport(3))["camera_id"] = json!("SYN-C");
    run.stop();
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Doubtful);
    let text = report.text();
    let sentences = "Doubtful recordings: images may be missing or not belong together\n  \
                     What to do: check the doubtful recordings before you use them, and the link \
                     of camera SYN-A\n";
    assert!(text.contains(sentences), "{text}");

    let mut run = Run::start();
    run.record("one", End::Valid);
    let facts =
        json!({"kind": "acquisition-error", "error_type": "timeout", "reason": "synthetic"});
    run.event("recovery-started", json!({"fault": facts}));
    run.stop();
    let text = run.report().text();
    let sentence = "What to do: check the doubtful recordings before you use them\n";
    assert!(text.contains(sentence), "{text}");
}

/// Nobody could tell whether a counter rose.
#[test]
fn a_session_without_readings_of_all_cameras_is_not_complete() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.read_counters();
    run.stop();
    assert_eq!(run.report().outcome(), Outcome::Complete);

    let last = |run: &Run| {
        let mut events = run.events.iter();
        events
            .rposition(|one| one["event"] == "integrity-counters")
            .unwrap()
    };
    let index = last(&run);
    run.events[index]["unavailable"] = json!({"SYN-A": []});
    let report = run.report();
    assert_eq!(states(&report), [("one", Valid)]);
    assert_eq!(report.outcome(), Outcome::Explained);
    assert_eq!(
        report.warnings(),
        [
            "Not every line about the transport counters or the number of frames has all values of \
          camera SYN-C, so a fault of it can be missing"
        ]
    );
    let outcome = "Outcome: explained - every request and file is accounted for, but something \
                   went wrong or is not known\n";
    assert!(report.text().contains(outcome), "{}", report.text());

    for _ in 0..2 {
        let index = last(&run);
        run.events.remove(index);
    }
    // The reading can still come if the log goes on.
    let end = run.events.pop().unwrap();
    let warnings = run.report().warnings().to_vec();
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].starts_with("The log has no end."));
    run.events.push(end);
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Explained);
    assert_eq!(
        report.warnings(),
        ["The log has no reading of the transport counters, so a fault of them can be missing"]
    );
}

/// What is recorded, whether the settings name the cameras, which ones the
/// readings name, and the expected warning.
#[test]
fn every_reading_has_to_name_all_cameras_of_the_settings() {
    let without_one = "has all values of camera SYN-C, so a fault of it can be missing";
    for (named, expected) in [
        (json!({"SYN-A": [], "SYN-C": []}), None),
        (json!({"SYN-A": []}), Some(without_one)),
        (json!({}), Some("values of camera SYN-A")),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.read_counters()["unavailable"] = named.clone();
        run.stop();
        let report = run.report();
        assert_eq!(states(&report), [("one", Valid)]);
        let mut warnings = report.warnings().iter();
        let warning = warnings.find(|one| one.contains("transport counters"));
        assert_eq!(warning.is_some(), expected.is_some(), "{named} {warning:?}");
        assert!(warning.is_none_or(|one| one.contains(expected.unwrap())));
        assert_eq!(report.outcome() == Outcome::Complete, expected.is_none());
    }
}

/// The overflows of camera SYN-C before and after a recording was handed over.
pub fn handed_over(before: &Value, after: &Value) -> Value {
    let counters = |overflows: &Value| {
        let mut cameras = json!({"SYN-A": no_faults(), "SYN-C": no_faults()});
        cameras["SYN-A"]["overflow_count"] = json!(7);
        cameras["SYN-C"]["overflow_count"] = overflows.clone();
        cameras
    };
    json!({"frame_ids_before": {}, "frame_id_sources": {}, "frame_ids_after": {},
        "transport_counters_before": counters(before), "transport_counters_after": counters(after),
        "recorder_state": "armed", "transport_counter_errors": {"before": null, "after": null}})
}

/// The recorder writes a fault for such a rise, so its line is missing here.
#[test]
fn counters_that_rise_while_a_recording_is_handed_over_raise_doubt() {
    for (before, after, state, outcome) in [
        (json!(3), json!(3), Valid, Outcome::Complete),
        (Value::Null, Value::Null, Valid, Outcome::Explained),
        (json!(0), json!(999_999), Doubtful, Outcome::Doubtful),
        // Nobody knows whether it rose, but no fault says so.
        (json!(3), Value::Null, Valid, Outcome::Explained),
    ] {
        let mut run = Run::start();
        run.record("before", End::Valid);
        read_counters(&mut run, Value::Null, &[]);
        run.record("one", End::Valid);
        run.record("next", End::Valid);
        // The recorder reads them before it writes the event.
        read_counters(&mut run, Value::Null, &[]);
        run.about(
            "one",
            "publication-continuity",
            handed_over(&before, &after),
        );
        run.record("after", End::Valid);
        run.stop();
        let report = run.report();
        assert_eq!(
            states(&report),
            [
                ("before", Valid),
                ("one", state),
                ("next", state),
                ("after", state)
            ],
            "{before} {after}"
        );
        assert_eq!(report.outcome(), outcome, "{before} {after}");
    }
}

/// The cameras can start again before the recorder looks at the counters.
#[test]
fn a_rise_during_a_handover_concerns_the_acquisition_of_the_recording() {
    let mut run = Run::start();
    run.record("before", End::Valid);
    read_counters(&mut run, Value::Null, &[]);
    run.record("one", End::Valid);
    run.record("next", End::Valid);
    run.recover();
    read_counters(&mut run, Value::Null, &[]);
    run.record("new", End::Valid);
    let rise = handed_over(&json!(0), &json!(1));
    run.about("one", "publication-continuity", rise)["capture_acquisition_index"] = json!(1);
    run.record("after", End::Valid);
    run.stop();
    let report = run.report();
    assert_eq!(
        states(&report),
        [
            ("before", Valid),
            ("one", Doubtful),
            ("next", Doubtful),
            ("new", Doubtful),
            ("after", Doubtful)
        ]
    );
    assert!(reason(&report, 1).contains("that no line before it explains"));
    assert!(reason(&report, 4).contains("after a transport counter rose"));
    assert_eq!(report.outcome(), Outcome::Doubtful);
}

/// The names of all counters whose rise is a fault.
const FAULT_COUNTERS: [&str; 7] = [
    "overflow_count",
    "camera_frame_lost_count",
    "camera_frame_corrupt_count",
    "trigger_ack_missing_count",
    "period_limit_violations",
    "frame_trigger_missed_count",
    "missing_camera_response_count",
];

#[test]
fn each_counter_is_compared_and_known_by_its_own_name() {
    for name in FAULT_COUNTERS {
        // A rise of only this one while a recording is handed over.
        let mut run = Run::start();
        run.record("one", End::Valid);
        let mut before = transport(2)["before"].clone();
        for (index, other) in FAULT_COUNTERS.iter().enumerate() {
            before[*other] = json!(10 + index);
        }
        let mut after = before.clone();
        after[name] = json!(90);
        run.about(
            "one",
            "publication-continuity",
            json!({"frame_ids_before": {}, "frame_id_sources": {}, "frame_ids_after": {},
                "transport_counters_before": {"SYN-A": before},
                "transport_counters_after": {"SYN-A": after}, "recorder_state": "armed",
                "transport_counter_errors": {"before": null, "after": null}}),
        );
        run.stop();
        let report = run.report();
        // This one alone is no fault, so the recorder does not report it as one.
        let hints = ["trigger_ack_missing_count", "missing_camera_response_count"];
        let is_hint = hints.contains(&name);
        let state = if is_hint { Valid } else { Doubtful };
        assert_eq!(states(&report), [("one", state)], "{name}");
        let mut warnings = report.warnings().iter();
        let is_shown = warnings.any(|one| {
            one.contains(&format!("the value 90 for {name} of camera SYN-A"))
                && one.contains("tells of a change from 1")
        });
        assert_eq!(is_shown, !is_hint, "{name} {:?}", report.warnings());

        // A reading without only this one.
        for (missing, state) in [(name, Doubtful), ("trigger_input_count", Valid)] {
            let mut run = Run::start();
            run.record("one", End::Valid);
            read_counters(&mut run, Value::Null, &[("SYN-A", missing)]);
            let mut fault = transport(2);
            fault["after"]["overflow_count"] = json!(0);
            fault["after"][name] = json!(2);
            fault["increments"] = json!({name: 2});
            run.event("integrity-fault", fault);
            run.stop();
            assert_eq!(states(&run.report()), [("one", state)], "{name} {missing}");
        }
    }
}

/// The recorder tells of the other counter only, although both rose.
#[test]
fn a_fault_can_leave_out_missing_answers_of_the_camera() {
    let mut run = Run::start();
    let mut fault = transport(2);
    fault["after"]["trigger_ack_missing_count"] = json!(3);
    fault["after"]["missing_camera_response_count"] = json!(1);
    run.event("integrity-fault", fault);
    run.stop();
    let report = run.report();
    assert_eq!(report.errors(), [] as [String; 0]);
}

#[test]
fn a_camera_that_has_counters_only_after_a_recording_is_shown() {
    let values = json!({"trigger_input_count": 0, "camera_trigger_output_count": 9,
        "overflow_count": 7, "camera_frame_lost_count": 0, "camera_frame_corrupt_count": 0,
        "trigger_ack_missing_count": 0, "period_limit_violations": 0,
        "frame_trigger_missed_count": 0, "missing_camera_response_count": 0,
        "unavailable_reasons": {}, "raw_diagnostics": {}});
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.about(
        "one",
        "publication-continuity",
        json!({"frame_ids_before": {}, "frame_id_sources": {}, "frame_ids_after": {},
            "transport_counters_before": {"SYN-A": values},
            "transport_counters_after": {"SYN-A": values, "SYN-C": values},
            "recorder_state": "armed",
            "transport_counter_errors": {"before": null, "after": null}}),
    );
    run.stop();
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Explained);
    let text = report.text();
    let sentence = "has all values of camera SYN-C, so a fault of it can be missing";
    assert!(text.contains(sentence), "{text}");
}

/// The interval is measured, so it is never exactly two periods.
#[test]
fn a_skip_is_located_although_the_interval_is_a_little_short() {
    for (interval, missing, state) in [
        (14_990_000, 1, Doubtful),
        (15_000_000, 1, Valid),
        (19_990_000, 1, Valid),
        (24_990_000, 2, Doubtful),
        (25_000_000, 2, Doubtful),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        let mut fault = corroborated(41);
        fault["frame_intervals_ns"]["SYN-C"] = json!(interval);
        run.event("integrity-fault", fault);
        skipped(&mut run, "SYN-C", missing);
        run.stop();
        assert_eq!(states(&run.report()), [("one", state)], "{interval}");
    }
}

/// Every recording that was stored as valid has all of these events.
#[test]
fn a_missing_event_about_a_recording_raises_doubt() {
    let misplaced = "does not fit to what the lines before it tell";
    for event in [
        "acknowledgement",
        "capture-complete",
        "frame-loss",
        "writer-start",
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.stop();
        run.events.retain(|one| one["event"] != event);
        let report = run.report();
        assert_eq!(states(&report), [("one", Contradictory)], "{event}");
        assert!(reason(&report, 0).ends_with(misplaced), "{event}");
        assert_eq!(report.outcome(), Outcome::Unknown, "{event}");
    }
    // This one proves nothing.
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.stop();
    run.events.retain(|one| one["event"] != "capacity-released");
    assert_eq!(run.report().outcome(), Outcome::Complete);
}

#[test]
fn the_captured_images_are_compared_with_the_stored_ones() {
    let from_file = "frame_counts is";
    let from_log = "of the log contradicts what is known about the validity";
    for (end, counts, reason_start) in [
        (End::Invalid, json!({"SYN-A": 4, "SYN-C": 4}), from_file),
        (End::Invalid, json!({"SYN-A": 5, "SYN-X": 4}), from_file),
        // No complete capture has these.
        (End::Valid, json!({"SYN-A": 4, "SYN-C": 4}), from_log),
        (End::Valid, json!({"SYN-A": 5, "SYN-X": 5}), from_log),
        (End::Valid, json!({"SYN-A": 5, "SYN-C": 4}), from_log),
        (End::Valid, json!({"SYN-A": 5}), from_log),
        (
            End::Valid,
            json!({"SYN-A": 5, "SYN-C": 5, "SYN-X": 5}),
            from_log,
        ),
        (End::Valid, json!({"SYN-A": 0, "SYN-C": 0}), from_log),
    ] {
        let mut run = Run::start();
        run.record("one", end);
        run.stop();
        let mut events = run.events.iter_mut();
        let capture = events.find(|one| one["event"] == "capture-complete");
        capture.unwrap()["frame_counts"] = counts.clone();
        let report = run.report();
        assert_eq!(states(&report), [("one", Contradictory)], "{counts}");
        assert!(reason(&report, 0).contains(reason_start), "{counts}");
    }
}

/// Nothing tells then whether the recording was made with those settings.
#[test]
fn a_recording_with_settings_that_the_log_does_not_mention_is_doubtful() {
    for remove_file in [false, true] {
        let mut run = Run::start();
        run.tune();
        run.record("one", End::Valid);
        run.stop();
        run.events
            .retain(|one| one["event"] != "configuration-applied");
        if remove_file {
            run.remove("effective-session-0001.toml");
        }
        let report = run.report();
        assert_eq!(states(&report), [("one", Doubtful)]);
        assert_eq!(report.outcome(), Outcome::Unknown);
    }
}

#[test]
fn a_revision_has_the_same_settings_everywhere_in_the_log() {
    for key in ["configuration_sha256", "requested_configuration_sha256"] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.recover();
        run.stop();
        let mut events = run.events.iter_mut();
        let second = events.rfind(|one| one["event"] == "startup").unwrap();
        second[key] = json!("ef".repeat(32));
        let report = run.report();
        assert_eq!(states(&report), [("one", Doubtful)], "{key}");
        assert_eq!(report.outcome(), Outcome::Inconsistent, "{key}");
        let error = &report.errors()[0];
        assert!(error.contains("has other settings"), "{error}");
    }
}

#[test]
fn an_acknowledgement_that_was_only_started_is_none() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.stop();
    run.events.retain(|one| one["phase"] != "completed");
    let report = run.report();
    assert_eq!(states(&report), [("one", Contradictory)]);
}

#[test]
fn counts_that_no_recorder_writes_are_not_used() {
    let many: serde_json::Map<_, _> = (0..17)
        .map(|camera| (format!("SYN-{camera}"), json!(5)))
        .collect();
    for counts in [many.into(), json!({"S".repeat(513): 5})] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.stop();
        let mut events = run.events.iter_mut();
        let capture = events.find(|one| one["event"] == "capture-complete");
        capture.unwrap()["frame_counts"] = counts;
        assert_eq!(states(&run.report()), [("one", Contradictory)]);
    }
}

/// The recorder logs the requested settings only when an acquisition starts.
#[test]
fn requested_settings_that_the_log_tells_later_are_compared_too() {
    let mut run = Run::start();
    run.tune();
    run.record("one", End::Valid);
    run.recover();
    run.stop();
    assert_eq!(states(&run.report()), [("one", Valid)]);
    let mut events = run.events.iter_mut();
    let second = events.rfind(|one| one["event"] == "startup").unwrap();
    second["requested_configuration_sha256"] = json!("ef".repeat(32));
    let report = run.report();
    assert_eq!(states(&report), [("one", Contradictory)]);
    assert!(reason(&report, 0).starts_with("requested_configuration_sha256 is"));
}

#[test]
fn a_fault_without_a_consequence_still_counts() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.event("integrity-fault", correspondence(41));
    run.event("integrity-fault", correspondence(41));
    run.stop_acquisition()["integrity_faults"] = json!([]);
    run.shut_down();
    let report = run.report();
    assert_eq!(states(&report), [("one", Valid)]);
    assert_eq!(report.outcome(), Outcome::Explained);
    let shown: Vec<_> = report.incidents().iter().collect();
    assert_eq!(shown.len(), 1);
    assert_eq!((shown[0].count, shown[0].last_line), (2, shown[0].line + 1));
}

/// The line of the writer says that the recording is valid. If another line
/// speaks against it, the file is not to blame.
#[test]
fn a_file_is_compared_with_what_the_writer_says() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.stop();
    let judged = run
        .events
        .iter()
        .position(|one| one["event"] == "frame-loss");
    let judged = &mut run.events[judged.unwrap()];
    judged["valid"] = json!(false);
    judged["losses"] = json!(["synthetic"]);
    let report = run.report();
    assert_ne!(states(&report), [("one", Valid)]);
    assert!(
        !reason(&report, 0).contains("in the file"),
        "{}",
        reason(&report, 0)
    );
    assert_eq!(report.outcome(), Outcome::Unknown);
}

/// A restart that cannot be read leaves the fault before it in force.
#[test]
fn a_damaged_restart_does_not_make_the_file_contradict_the_log() {
    let mut run = Run::start();
    run.record("one", End::Incomplete);
    run.record("two", End::Valid);
    run.stop();
    let restarts = |event: &Value| event["event"] == "recovery-restarting";
    let line = run.events.iter().position(restarts).unwrap();
    let mut lines: Vec<_> = run.events.iter().map(ToString::to_string).collect();
    lines[line].insert(0, '#');
    run.write("runtime.jsonl", (lines.join("\n") + "\n").as_bytes());
    let report = RunReport::new(run.path());
    assert_eq!(states(&report), [("one", Incomplete), ("two", Doubtful)]);
    assert_eq!(report.outcome(), Outcome::Unknown);
}

/// The reason is not that somebody took it away.
#[cfg(unix)]
#[test]
fn a_settings_file_without_permission_is_named_with_the_reason() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.stop();
    let settings = run.file("effective-session.toml");
    fs::set_permissions(&settings, fs::Permissions::from_mode(0o000)).unwrap();
    // Permissions do not hold for everybody.
    if let Err(problem) = fs::read(&settings) {
        let report = run.report();
        let errors = report.errors().join("\n");
        assert!(errors.contains(&problem.to_string()), "{errors}");
    }
}
