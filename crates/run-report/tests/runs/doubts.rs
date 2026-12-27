//! Events that speak against a session or a recording, and those that do not.

use crate::{incidents::of, run::*};
use cam_recorder_run_report::{Outcome, RequestState::*, RunReport};
use serde_json::{Value, json};

const NO_COUNTERS: &str = "camera group does not expose transport counters";
pub const SECOND_NS: u64 = 1_000_000_000;

fn reason(report: &RunReport, request: usize) -> &str {
    report.requests()[request].reason.as_deref().unwrap_or("")
}

pub fn skipped(run: &mut Run, camera: &str, missing: u64) {
    run.event(
        "integrity-fault",
        json!({"kind": "skipped-frame-triggers", "reason": "fewer frames than Frame Triggers",
            "camera_id": camera, "generated_frame_triggers": 900, "delivered_frames": 900 - missing}),
    );
}

/// The first camera group after a skip shows a longer interval.
pub fn correspondence(group: u64) -> Value {
    json!({"kind": "frame-trigger-correspondence", "reason": "different Frame Triggers",
        "frame_intervals_ns": {"SYN-A": 10_000_000, "SYN-C": 20_000_000},
        "frame_period_ns": 10_000_000, "frame_ids": {"SYN-A": group, "SYN-C": group},
        "frame_timestamps_ns": {"SYN-A": 1, "SYN-C": 10_000_001}})
}

pub fn transport(overflows: u64) -> Value {
    let counters = |overflows| {
        json!({"trigger_input_count": 0, "camera_trigger_output_count": 9,
            "overflow_count": overflows, "camera_frame_lost_count": 0,
            "camera_frame_corrupt_count": 0, "trigger_ack_missing_count": 0,
            "period_limit_violations": 0, "frame_trigger_missed_count": 0,
            "missing_camera_response_count": 0, "unavailable_reasons": {}, "raw_diagnostics": {}})
    };
    json!({"kind": "transport", "reason": "transport fault evidence increased",
        "camera_id": "SYN-A", "increments": {"overflow_count": overflows},
        "before": counters(0), "after": counters(overflows)})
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

fn route(validated: bool, high: bool) -> Value {
    json!({"validated": validated, "details": {"adapter": "synthetic",
        "signal_mode": "single-ended", "input_bias": "pull-up",
        "output_inversion": "not-inverted", "front_gpi1_high": high,
        "front_gpo1_source": "GND"}})
}

fn change(event: &mut Value, changes: &Value) {
    let changes = changes.as_object().unwrap().clone();
    event.as_object_mut().unwrap().extend(changes);
}

/// One valid recording in a session that ends well.
fn with_events(events: &[(&str, Value)]) -> RunReport {
    let mut run = Run::start();
    for (name, facts) in events {
        run.event(name, facts.clone());
    }
    run.record("one", End::Valid);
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
        ("acquisition-stopped", json!({"observation_losses": 4})),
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
        (
            "acquisition-stopped",
            json!({"camera_timing": timing(&json!({"frame_id_gaps": 1}))}),
        ),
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
        ("lifecycle", json!({"state": "melting"})),
        (
            "lifecycle",
            json!({"state": "armed", "request_gate": "ajar"}),
        ),
        (
            "shutdown-requested",
            json!({"reason": "runtime-log-failure"}),
        ),
        ("shutdown-requested", json!({"reason": "writer-failure"})),
        (
            "shutdown-requested",
            json!({"reason": "acquisition-integrity-fault"}),
        ),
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
        ("acknowledgement-startup", route(false, true)),
        ("acknowledgement-startup", route(true, false)),
        (
            "camera-timing",
            json!({"cameras": timing(&json!({"frame_id_gaps": 1}))}),
        ),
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
        (
            "recovery-history-ready",
            json!({"pre_trigger_frames": 2, "outstanding_segments": 0}),
        ),
        (
            "recovery-acquisition-stopped",
            json!({"acknowledgement_output": "low", "frame_triggers_stopped": true,
                "outstanding_segments": 0}),
        ),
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
}

/// These events are about a recording, but they tell of the recorder.
#[test]
fn an_unusual_event_about_a_recording_counts() {
    let continued = json!({"frame_ids_before": {}, "frame_id_sources": {"SYN-A": "synthetic"},
        "transport_counters_before": {}, "recorder_state": "armed", "frame_ids_after": {},
        "transport_counter_errors": {"before": null, "after": null},
        "transport_counters_after": {}});
    let drained = json!({"frame_ids_before": {}, "frame_id_sources": {},
        "transport_counters_before": null, "reason": "shutdown", "rearm_expected": false,
        "transport_counter_errors": {"before": NO_COUNTERS, "after": null}});
    let acknowledged = json!({"phase": "completed", "failure": null, "repeated_failure": false,
        "high_started_ns": 1, "high_completed_ns": 2, "low_started_ns": 3,
        "low_completed_ns": 4});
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
            &acknowledged,
            json!({}),
            Outcome::Complete,
        ),
        (
            "acknowledgement",
            &acknowledged,
            json!({"phase": "stuck"}),
            Outcome::Explained,
        ),
        (
            "acknowledgement",
            &acknowledged,
            json!({"low_completed_ns": 0}),
            Outcome::Explained,
        ),
        (
            "acknowledgement",
            &acknowledged,
            json!({"phase": "command-issued", "low_completed_ns": 0}),
            Outcome::Complete,
        ),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        change(run.about("one", event, usual.clone()), &changes);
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
    let changed = "acknowledgement_route_startup";
    for (changes, state, outcome) in [
        (
            json!({changed: route(true, true)}),
            Valid,
            Outcome::Complete,
        ),
        (
            json!({changed: route(false, true)}),
            Valid,
            Outcome::Explained,
        ),
        (json!({changed: null}), Valid, Outcome::Explained),
        // The file has another source.
        (
            json!({"source": "telepathy"}),
            Contradictory,
            Outcome::Inconsistent,
        ),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.stop();
        let mut events = run.events.iter_mut();
        change(
            events.find(|one| one["event"] == "request").unwrap(),
            &changes,
        );
        let report = run.report();
        assert_eq!(states(&report), [("one", state)], "{changes}");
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
    let lifecycle = |state| ("lifecycle", json!({"state": state, "request_gate": "open"}));
    let followers = [
        "frame_trigger_missed_count",
        "missing_camera_response_count",
    ];
    let reasons = json!({followers[0]: "synthetic", followers[1]: "synthetic"});
    let report = with_events(&[
        lifecycle("hardware-ready"),
        lifecycle("arming"),
        lifecycle("armed"),
        lifecycle("capturing_post"),
        lifecycle("writer_busy"),
        lifecycle("tuning-draining"),
        lifecycle("frame-triggers-stopped"),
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
    ]);
    assert_eq!(report.outcome(), Outcome::Complete, "{}", report.text());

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
    assert_eq!(states(&report), [("one", Valid)]);
    assert_eq!(report.outcome(), Outcome::Explained);
    assert!(report.warnings()[0].contains("how acquisition 1 ended"));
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
    let facts = json!({"kind": "acquisition-error", "reason": "synthetic",
        "error_type": "timeout"});
    let episode = json!({"fault": facts, "episode_attempts": 1, "elapsed_ns": 5,
        "message": "synthetic", "reason": "synthetic", "pre_trigger_frames": 2,
        "outstanding_segments": 0, "trigger_gate_open": true, "trigger_eligible": true});
    for (event, summary) in [
        ("recovery-started", json!({"fault": facts})),
        ("recovery-retry", episode.clone()),
        ("recovery-complete", episode.clone()),
        ("recovery-cancelled", episode.clone()),
        ("recovery-failed", episode),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event(event, summary.clone());
        run.stop();
        let report = run.report();
        assert_eq!(states(&report), [("one", Doubtful)], "{event}");
        assert!(reason(&report, 0).contains("no line of its own"), "{event}");

        // The same summary of a fault with a line of its own, after the verdict.
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event("integrity-fault", facts.clone());
        if event != "recovery-started" {
            // The cameras can run again by then.
            run.recover();
        }
        run.event(event, summary);
        run.stop();
        let report = run.report();
        assert_eq!(states(&report), [("one", Valid)], "{event}");
        assert_eq!(report.outcome(), Outcome::Explained, "{event}");
    }
    let report = stopped_with("acquisition-stopped", &json!({"integrity_faults": [facts]}));
    assert_eq!(states(&report), [("one", Doubtful)]);
    let shown = report.incidents().iter().next().unwrap();
    assert_eq!(shown.kind.as_deref(), Some("acquisition-error"));

    // The line of its own is about another acquisition.
    let mut run = Run::start();
    run.event("integrity-fault", facts.clone());
    run.recover();
    run.record("one", End::Valid);
    run.stop_acquisition()["integrity_faults"] = json!([facts]);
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

/// The transfer times show which recording has the gap.
#[test]
fn a_located_skip_does_not_affect_the_recordings_before_it() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.accept("two");
    run.about("two", "integrity-fault", correspondence(41));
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

/// After a skip all groups are shifted until the cameras start again.
#[test]
fn a_fault_affects_every_recording_that_is_judged_after_it() {
    for with_count in [false, true] {
        let mut run = Run::start();
        run.record("before", End::Valid);
        run.accept("during");
        run.event("integrity-fault", correspondence(41));
        run.finish("during", End::Valid);
        run.record("after", End::Valid);
        if with_count {
            skipped(&mut run, "SYN-C", 1);
        }
        run.recover();
        run.record("restarted", End::Valid);
        run.stop();
        let report = run.report();
        assert_eq!(
            states(&report),
            [
                ("before", Valid),
                ("during", Doubtful),
                ("after", Doubtful),
                ("restarted", Valid)
            ]
        );
        assert_eq!(report.outcome(), Outcome::Doubtful);
        assert!(reason(&report, 1).contains("after the fault in line"));
    }
}

#[test]
fn a_lost_frame_affects_every_recording_that_is_judged_after_it() {
    let mut run = Run::start();
    run.event(
        "frame-loss",
        json!({"phase": "observed", "camera_id": "SYN-A", "frame_id": 7, "timestamp_ns": null,
            "status": "dropped", "source": "framegrabber_sdk", "error_code": null,
            "error_description": null}),
    );
    run.record("one", End::Valid);
    run.stop();
    let report = run.report();
    assert_eq!(states(&report), [("one", Doubtful)]);
    let text = report.text();
    assert!(text.contains("and the link of camera SYN-A\n"), "{text}");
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
    let mut run = Run::start();
    run.record("one", End::Valid);
    skipped(&mut run, "SYN-C", 1);
    run.accept("two");
    run.about("two", "integrity-fault", correspondence(41));
    run.finish("two", End::Invalid);
    run.stop();
    assert_eq!(states(&run.report()), [("one", Doubtful), ("two", Invalid)]);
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
        run.event("integrity-fault", correspondence(41));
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

#[test]
fn more_acquisitions_than_can_be_compared_raise_doubt() {
    for (acquisitions, state) in [(4096, Valid), (4097, Doubtful)] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        for acquisition in 2..=acquisitions {
            let next = json!({"next_acquisition_index": acquisition});
            run.event("recovery-restarting", next);
            run.acquisition = acquisition;
            run.event("integrity-fault", correspondence(41));
        }
        assert_eq!(states(&run.report()), [("one", state)], "{acquisitions}");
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
fn read_counters(run: &mut Run, error: Value, missing: &[(&str, &str)]) {
    run.wait(SECOND_NS);
    let reading = run.read_counters();
    reading["error"] = error;
    for (camera, counter) in missing {
        let counters = reading["unavailable"][*camera].as_array_mut().unwrap();
        counters.push(json!(counter));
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
        run.record("after", End::Valid);
        run.recover();
        run.record("restarted", End::Valid);
        run.stop();
        let report = run.report();
        assert_eq!(
            states(&report),
            [
                ("before", Valid),
                ("one", state),
                ("after", Doubtful),
                ("restarted", Valid)
            ],
            "{what}"
        );
        if state == Doubtful {
            assert!(reason(&report, 1).contains("the transport counters were not read in between"));
        }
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
            "Not every reading of the transport counters names camera SYN-C, so a fault of it can be \
          missing"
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
type ReadingsCase<'a> = (fn(&mut Run), bool, &'a Value, Option<&'a str>);

/// The settings in a damaged log can lack the cameras that the files have.
#[test]
fn settings_and_files_tell_which_cameras_the_readings_have_to_name() {
    let without_one = "Not every reading of the transport counters names camera SYN-C, so a fault \
                       of it can be missing";
    let without_any =
        "The readings of the transport counters name no camera, so a fault can be missing";
    let (none, one) = (json!({}), json!({"SYN-A": []}));
    let both = json!({"SYN-A": [], "SYN-C": []});
    let foreign = |run: &mut Run| run.store("other", End::Valid);
    let own = |run: &mut Run| run.record("one", End::Valid);
    let nothing = |_: &mut Run| ();
    let cases: [ReadingsCase; 8] = [
        (nothing, true, &one, Some(without_one)),
        (nothing, true, &both, None),
        (nothing, false, &none, Some(without_any)),
        (nothing, false, &one, None),
        (own, false, &none, Some("names camera SYN-A")),
        (own, false, &one, Some(without_one)),
        (own, false, &both, None),
        // It says nothing about the cameras of this session.
        (foreign, false, &one, None),
    ];
    for (index, (prepare, has_settings, named, expected)) in cases.into_iter().enumerate() {
        let mut run = Run::start();
        prepare(&mut run);
        run.stop();
        for event in &mut run.events {
            if event["event"] == "startup" && !has_settings {
                event["resolved_configuration"] = json!({});
            }
            if event["event"] == "integrity-counters" {
                event["unavailable"] = named.clone();
            }
        }
        let report = run.report();
        assert_ne!(report.outcome(), Outcome::Unknown, "{index}");
        let mut warnings = report.warnings().iter();
        let warning = warnings.find(|one| one.contains("transport counters"));
        assert_eq!(warning.is_some(), expected.is_some(), "{index} {warning:?}");
        assert!(warning.is_none_or(|one| one.contains(expected.unwrap())));
    }
}

/// The overflows of camera SYN-C before and after a recording was handed over.
fn handed_over(before: &Value, after: &Value) -> Value {
    let counters = |overflows: &Value| {
        let camera = |overflows: &Value| {
            json!({"trigger_input_count": 0, "camera_trigger_output_count": 9,
                "overflow_count": overflows, "camera_frame_lost_count": 0,
                "camera_frame_corrupt_count": 0, "trigger_ack_missing_count": 0,
                "period_limit_violations": 0, "frame_trigger_missed_count": 0,
                "missing_camera_response_count": 0, "unavailable_reasons": {},
                "raw_diagnostics": {}})
        };
        json!({"SYN-A": camera(&json!(7)), "SYN-C": camera(overflows)})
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
        (Value::Null, Value::Null, Valid, Outcome::Complete),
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
    run.record("one", End::Valid);
    run.record("next", End::Valid);
    run.accept("after");
    run.recover();
    read_counters(&mut run, Value::Null, &[]);
    run.record("new", End::Valid);
    run.about(
        "one",
        "publication-continuity",
        handed_over(&json!(0), &json!(1)),
    );
    run.finish("after", End::Valid);
    for event in &mut run.events {
        if event["event_id"] != json!(id("new")) && event.get("capture_acquisition_index").is_some()
        {
            event["capture_acquisition_index"] = json!(1);
        }
    }
    run.stop();
    let report = run.report();
    assert_eq!(
        states(&report),
        [
            ("before", Valid),
            ("one", Doubtful),
            ("next", Doubtful),
            ("after", Doubtful),
            ("new", Doubtful)
        ]
    );
    assert!(reason(&report, 1).contains("around the end of this recording"));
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
        assert_eq!(states(&report), [("one", Doubtful)], "{name}");
        let shown = &of(&report, "publication-continuity")[0].description;
        assert!(
            shown.starts_with(&format!("{name} of camera SYN-A was 1")),
            "{shown}"
        );
        assert!(shown.ends_with("before and 90 after it"), "{shown}");

        // A reading without only this one.
        for (missing, state) in [(name, Doubtful), ("trigger_input_count", Valid)] {
            let mut run = Run::start();
            run.record("one", End::Valid);
            read_counters(&mut run, Value::Null, &[("SYN-A", missing)]);
            let mut fault = transport(2);
            fault["increments"] = json!({name: 2});
            run.event("integrity-fault", fault);
            run.stop();
            assert_eq!(states(&run.report()), [("one", state)], "{name} {missing}");
        }
    }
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
    let sentence = "overflow_count of camera SYN-C was unknown before and 7 after it";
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
        (25_000_000, 2, Valid),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        let mut fault = correspondence(41);
        fault["frame_intervals_ns"]["SYN-C"] = json!(interval);
        run.event("integrity-fault", fault);
        skipped(&mut run, "SYN-C", missing);
        run.stop();
        assert_eq!(states(&run.report()), [("one", state)], "{interval}");
    }
}

/// The log is whole for its reader, but it lacks an event that every stored
/// recording has.
#[test]
fn a_missing_event_about_a_recording_raises_doubt() {
    use Outcome::{Inconsistent, Unknown};
    for (event, missing, outcome) in [
        ("capture-complete", "how many images were captured", Unknown),
        (
            "frame-loss",
            "not every line about its capture comes before it",
            Unknown,
        ),
        ("writer-start", "that writing it began", Inconsistent),
        (
            "acknowledgement",
            "that its request was acknowledged",
            Inconsistent,
        ),
        (
            "capacity-released",
            "that its slot became free again",
            Inconsistent,
        ),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.stop();
        run.events.retain(|one| one["event"] != event);
        let report = run.report();
        assert_eq!(states(&report), [("one", Unconfirmed)], "{event}");
        assert!(reason(&report, 0).ends_with(missing), "{event}");
        assert_eq!(report.outcome(), outcome, "{event}");
    }
}

#[test]
fn the_captured_images_are_compared_with_the_stored_ones() {
    let from_file = "frame_counts is";
    let from_log = "of the log contradicts what is known about the validity";
    for (counts, reason_start) in [
        (json!({"SYN-A": 4, "SYN-C": 4}), from_file),
        (json!({"SYN-A": 5, "SYN-X": 5}), from_file),
        // No complete capture has these.
        (json!({"SYN-A": 5, "SYN-C": 4}), from_log),
        (json!({"SYN-A": 5}), from_log),
        (json!({"SYN-A": 5, "SYN-C": 5, "SYN-X": 5}), from_log),
        (json!({"SYN-A": 0, "SYN-C": 0}), from_log),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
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
fn a_recording_with_settings_that_the_log_does_not_mention_is_unconfirmed() {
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
        assert_eq!(states(&report), [("one", Unconfirmed)]);
        assert!(reason(&report, 0).ends_with("the settings of revision 1"));
        assert_eq!(report.outcome(), Outcome::Inconsistent);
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
    assert_eq!(states(&report), [("one", Unconfirmed)]);
    assert!(reason(&report, 0).ends_with("that its request was acknowledged"));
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
fn the_end_of_another_acquisition_does_not_count() {
    let mut run = Run::start();
    run.recover();
    run.events.remove(3);
    run.stop();
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Explained);
    assert!(report.warnings()[0].contains("how acquisition 1 ended"));

    // The cameras stop again before the second acquisition is announced.
    let mut run = Run::start();
    run.recover();
    run.events.remove(3);
    run.events.pop();
    run.stop();
    let names: Vec<_> = run.events.iter().map(|one| &one["event"]).collect();
    assert_eq!(
        names,
        [
            "session-start",
            "startup",
            "integrity-counters",
            "recovery-restarting",
            "acquisition-stopped",
            "shutdown-complete"
        ]
    );
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Explained);
    assert!(report.warnings()[0].contains("how acquisition 1 ended"));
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

#[test]
fn faults_of_more_cameras_than_can_be_compared_raise_doubt() {
    let late = |cameras: Vec<String>| {
        let mut fault = correspondence(41);
        let intervals: serde_json::Map<_, _> = cameras
            .into_iter()
            .map(|camera| (camera, json!(20_000_000)))
            .collect();
        fault["frame_intervals_ns"] = intervals.into();
        fault
    };
    let many = |count| late((0..count).map(|camera| format!("SYN-{camera}")).collect());
    for (fault, state) in [
        (many(64), Valid),
        (many(65), Doubtful),
        (late(vec!["S".repeat(512)]), Valid),
        (late(vec!["S".repeat(513)]), Doubtful),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event("integrity-fault", fault);
        run.stop();
        assert_eq!(states(&run.report()), [("one", state)]);
    }
}
