//! Facts that a session tells in more than one place, and not the same.

use crate::{
    doubts::{correspondence, handed_over, read_counters, skipped, timing, transport},
    run::*,
};
use cam_recorder_run_report::{Outcome, RequestState, RequestState::*, RunReport};
use serde_json::{Value, json};

fn assert_contradicts(report: &RunReport, state: RequestState, about: &impl std::fmt::Debug) {
    assert_eq!(states(report), [("one", state)], "{about:?}");
    let outcome = report.outcome();
    assert!(
        matches!(outcome, Outcome::Unknown | Outcome::Inconsistent),
        "{about:?}: {outcome:?}"
    );
    assert!(report.has_errors(), "{about:?}");
}

fn recorded() -> Run {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.stop();
    run
}

fn event<'a>(run: &'a mut Run, name: &str) -> &'a mut Value {
    let mut events = run.events.iter_mut();
    events.find(|event| event["event"] == name).unwrap()
}

#[test]
fn a_start_tells_the_same_as_its_own_settings() {
    for (key, value, state) in [
        ("frame_rate_hz", json!(200.0), Contradictory),
        ("pre_trigger_frames", json!(3), Contradictory),
        ("post_trigger_frames", json!(4), Contradictory),
        ("camera_count", json!(3), Contradictory),
        ("filename_template", json!("other"), Doubtful),
        ("keyboard_binding", json!("F9"), Doubtful),
        ("keyboard_binding", Value::Null, Doubtful),
        ("front_gpio_enabled", json!(true), Doubtful),
        ("recording_capacity", json!(7), Doubtful),
    ] {
        let mut run = recorded();
        event(&mut run, "startup")[key] = value;
        assert_contradicts(&run.report(), state, &key);
    }
}

/// The log agrees with itself, but not with the files.
#[test]
fn the_log_has_the_settings_of_the_files() {
    for (key, section, value) in [
        ("frame_rate_hz", "hardware", json!(200.0)),
        ("pre_trigger_frames", "recording", json!(3)),
        ("post_trigger_frames", "recording", json!(4)),
    ] {
        let mut run = recorded();
        let startup = event(&mut run, "startup");
        startup[key] = value.clone();
        startup["resolved_configuration"][section][key] = value;
        assert_contradicts(&run.report(), Contradictory, &key);
    }
    let mut run = recorded();
    event(&mut run, "startup")["resolved_configuration"]["camera3"]["hardware_id"] = json!("SYN-X");
    assert_contradicts(&run.report(), Contradictory, &"hardware_id");
    for settings in ["resolved_configuration", "requested_configuration"] {
        let mut run = recorded();
        event(&mut run, "startup")[settings]["camera"]["gain_db"] = json!(2.5);
        assert_contradicts(&run.report(), Contradictory, &settings);
    }
}

/// The log and the recordings agree.
#[test]
fn a_changed_settings_file_raises_doubt() {
    let run = recorded();
    let text = settings(0).toml.replace("gain_db = 1.5", "gain_db = 2.5");
    run.write("effective-session.toml", text.as_bytes());
    let report = run.report();
    assert_contradicts(&report, Doubtful, &"gain_db");
    assert_eq!(
        report.requests()[0].reason.as_deref(),
        Some("the settings of revision 0 are not the same in their file and in the log")
    );
}

/// Tuning can change the window, which then belongs to the new revision.
#[test]
fn other_events_have_the_settings_of_their_revision() {
    let timing = |rate: f64| {
        json!({"cameras": {"SYN-A": {"configured_rate_hz": rate, "observed_rate_hz": null,
            "receive_rate_hz": null, "clock_source": "camera", "observed_frames": 10,
            "frame_id_gaps": 0, "nonmonotonic_timestamps": 0, "longest_interval_ns": 10_000_000,
            "drift_ns": 0, "segment_rate_hz": null, "interval_stddev_ns": null, "stall_count": 0,
            "drift_ppm": null, "sustained_drift": false}}})
    };
    for (rate, is_same) in [(100.0, true), (99.0, false)] {
        let mut run = Run::start();
        run.tune();
        run.record("one", End::Valid);
        run.event("camera-timing", timing(rate));
        run.stop();
        let report = run.report();
        if is_same {
            assert_eq!(states(&report), [("one", Valid)]);
            assert_eq!(report.outcome(), Outcome::Complete);
        } else {
            assert_contradicts(&report, Doubtful, &rate);
        }
    }
}

/// The recorder starts the cameras again then, also with settings that it does
/// not keep.
#[test]
fn tuning_can_change_what_no_line_tells() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    read_counters(&mut run, Value::Null, &[]);
    run.about(
        "one",
        "publication-continuity",
        handed_over(&json!(6), &json!(6)),
    );
    run.tune();
    let locked = run.events.len() - 1;
    let tried = timing(&json!({"configured_rate_hz": 33.0}));
    run.event("camera-timing", json!({"cameras": tried}));
    // Another thread already has the new revision.
    run.reject("tuning");
    let applied = run.events.len() - 4;
    run.events.swap(locked, locked + 1);
    let early = run.events.pop().unwrap();
    assert_eq!(run.events[applied]["event"], "configuration-applied");
    run.events.insert(applied, early);
    run.record("two", End::Valid);
    run.about(
        "two",
        "publication-continuity",
        handed_over(&json!(0), &json!(0)),
    );
    run.stop();
    let report = run.report();
    assert_eq!(states(&report), [("one", Valid), ("two", Valid)]);
    assert_eq!(report.outcome(), Outcome::Complete, "{:?}", report.errors());

    // The same values without tuning.
    let is_tuning = |event: &Value| {
        let name = event["event"].as_str().unwrap();
        name.starts_with("tuning-") || event["state"] == "tuning-draining"
    };
    run.events.retain(|event| !is_tuning(event));
    run.events
        .retain(|event| event["event"] != "configuration-applied");
    assert_ne!(run.report().outcome(), Outcome::Complete);
}

/// Every line is about the cameras and the settings of the session.
#[test]
fn no_line_names_other_cameras_or_settings() {
    let mut fault = correspondence(41);
    fault["frame_ids"] = json!({"SYN-X": 4});
    let mut transport = transport(1);
    transport["camera_id"] = json!("SYN-X");
    for (name, key, value) in [
        (
            "acquisition-stopped",
            "observed_counts",
            json!({"SYN-X": 9}),
        ),
        ("acquisition-stopped", "integrity_faults", json!([fault])),
        (
            "acquisition-stopped",
            "integrity_faults",
            json!([transport]),
        ),
        ("acquisition-stopped", "configuration_revision", json!(7)),
        ("integrity-counters", "unavailable", json!({"SYN-X": []})),
        ("request", "recording_capacity", json!(3)),
        ("capacity-released", "recording_capacity", json!(1)),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.stop();
        event(&mut run, name)[key] = value;
        assert_contradicts(&run.report(), Doubtful, &(name, key));
    }
}

#[test]
fn both_lines_about_an_acknowledgement_have_its_times() {
    for key in ["high_started_ns", "high_completed_ns"] {
        let mut run = recorded();
        event(&mut run, "acknowledgement")[key] = json!(77);
        assert_contradicts(&run.report(), Doubtful, &key);
    }
}

#[test]
fn a_second_capture_cannot_replace_the_frame_counts() {
    let other = json!({"frame_counts": {"SYN-A": 5, "SYN-C": 4}});
    let same = json!({"frame_counts": {"SYN-A": 5, "SYN-C": 5}});
    for is_first in [true, false] {
        let mut run = Run::start();
        run.accept("one");
        if is_first {
            run.about("one", "capture-complete", other.clone());
        }
        run.finish("one", End::Valid);
        if !is_first {
            run.about("one", "capture-complete", other.clone());
        }
        run.stop();
        assert_contradicts(&run.report(), Contradictory, &is_first);
    }
    let mut run = Run::start();
    run.accept("one");
    run.about("one", "capture-complete", same);
    run.finish("one", End::Valid);
    run.stop();
    assert_eq!(states(&run.report()), [("one", Valid)]);
}

/// Each line looks sound on its own.
#[test]
fn a_counter_that_rises_between_two_lines_raises_doubt() {
    let handovers = |last: Option<u64>| {
        let mut run = Run::start();
        for (name, count) in [("one", 0), ("two", last.unwrap_or(0))] {
            run.record(name, End::Valid);
            run.about(
                name,
                "publication-continuity",
                handed_over(&json!(count), &json!(count)),
            );
        }
        run
    };
    let mut run = handovers(None);
    run.stop();
    assert_eq!(run.report().outcome(), Outcome::Complete);

    let mut run = handovers(Some(1));
    run.stop();
    let report = run.report();
    assert_eq!(states(&report)[1], ("two", Doubtful));
    assert_eq!(report.outcome(), Outcome::Doubtful);
    let sentence = "has the value 1 for overflow_count of camera SYN-C, but no line before it \
                    tells of a change from 0";
    assert!(
        report.warnings()[0].contains(sentence),
        "{:?}",
        report.warnings()
    );

    // Only the end of the acquisition tells of it.
    let mut run = handovers(None);
    run.stop_acquisition()["transport_counters"] = json!({"SYN-C": transport(1)["after"]});
    run.shut_down();
    let report = run.report();
    assert_eq!(states(&report), [("one", Doubtful), ("two", Doubtful)]);
    assert_eq!(report.outcome(), Outcome::Doubtful);
}

/// The counters can be other ones after the cameras were started again, and an
/// older line can wait in the queue while a fault is told.
#[test]
fn a_counter_that_changed_for_a_known_reason_raises_no_doubt() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    read_counters(&mut run, Value::Null, &[]);
    run.about(
        "one",
        "publication-continuity",
        handed_over(&json!(0), &json!(0)),
    );
    let mut fault = transport(3);
    fault["camera_id"] = json!("SYN-C");
    run.event("integrity-fault", fault);
    run.about(
        "one",
        "publication-continuity",
        handed_over(&json!(0), &json!(0)),
    );
    run.recover();
    run.record("two", End::Valid);
    run.about(
        "two",
        "publication-continuity",
        handed_over(&json!(1), &json!(1)),
    );
    run.stop();
    let report = run.report();
    assert_eq!(states(&report)[1], ("two", Valid));
    assert!(!report.warnings().iter().any(|one| one.contains("overflow")));
}

#[test]
fn a_fault_tells_every_counter_that_rose() {
    for (key, value) in [("after", json!(1)), ("increments", json!(1))] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        read_counters(
            &mut run,
            Value::Null,
            &[("SYN-A", "camera_frame_lost_count")],
        );
        let mut fault = transport(1);
        fault[key]["camera_frame_lost_count"] = value;
        run.event("integrity-fault", fault);
        run.stop();
        assert_contradicts(&run.report(), Doubtful, &key);
    }
}

/// Only one skip is located, whatever the words are.
#[test]
fn a_fault_in_other_words_is_the_same_fault() {
    let with = |change: &dyn Fn(&mut Value)| {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event("integrity-fault", correspondence(41));
        let mut again = correspondence(41);
        change(&mut again);
        run.event("integrity-fault", again);
        skipped(&mut run, "SYN-C", 2);
        run.stop();
        states(&run.report())[0].1
    };
    assert_eq!(with(&|again| *again = correspondence(42)), Valid);
    assert_eq!(with(&|_| {}), Doubtful);
    assert_eq!(
        with(&|again| again["reason"] = json!("SYN-C was late")),
        Doubtful
    );
    for (key, value) in [
        ("frame_ids", json!(42)),
        ("frame_timestamps_ns", json!(999_000_000)),
    ] {
        let state = with(&|again| again[key]["SYN-C"] = value.clone());
        assert_eq!(state, Doubtful, "{key}");
    }
}

/// The place of a line tells which recordings a fault concerns.
#[test]
fn lines_in_another_order_than_their_times_raise_doubt() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.event("integrity-fault", correspondence(41));
    run.stop();
    assert_eq!(states(&run.report()), [("one", Valid)]);
    let place = |run: &Run, name: &str| {
        let mut events = run.events.iter();
        events.position(|event| event["event"] == name).unwrap()
    };
    // The recording was judged after the fault.
    let (judged, fault) = (place(&run, "frame-loss"), place(&run, "integrity-fault"));
    run.events[fault]["monotonic_ns"] =
        json!(run.events[judged]["monotonic_ns"].as_u64().unwrap() - 1);
    assert_contradicts(&run.report(), Doubtful, &"order");
}

#[test]
fn the_end_of_an_acquisition_counts_no_loss_that_no_line_tells_of() {
    let gaps = timing(&json!({"frame_id_gaps": 1, "observed_frames": 900}));
    let other = timing(&json!({"observed_frames": 899}));
    for (key, value) in [
        ("observation_losses", json!(4)),
        ("camera_timing", gaps),
        ("camera_timing", other),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.stop_acquisition()[key] = value;
        run.shut_down();
        assert_contradicts(&run.report(), Doubtful, &key);
    }
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.event(
        "integrity-fault",
        json!({"kind": "acquisition-error", "reason": "synthetic",
        "error_type": "TimeoutError"}),
    );
    run.stop_acquisition()["observation_losses"] = json!(1);
    run.shut_down();
    assert_eq!(states(&run.report()), [("one", Valid)]);
}
