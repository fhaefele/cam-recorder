//! Facts that a session tells in more than one place, and not the same.

use crate::{
    doubts::{correspondence, handed_over, read_counters, skipped, timing, transport},
    run::*,
};
use cam_recorder_run_report::{Outcome, RequestState, RequestState::*, RunReport};
use serde_json::{Value, json};
use std::fs;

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
        ("pre_trigger_frames", json!(3), Doubtful),
        ("post_trigger_frames", json!(4), Doubtful),
        ("camera_count", json!(3), Doubtful),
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

#[test]
fn a_revision_without_settings_is_a_contradiction() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.tune();
    run.stop();
    assert_eq!(run.report().outcome(), Outcome::Complete);
    run.events
        .retain(|event| event["event"] != "configuration-applied");
    assert_contradicts(&run.report(), Doubtful, &"revision");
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
    // Another thread still has the settings before.
    run.reject("tuning");
    run.events.last_mut().unwrap()["configuration_revision"] = json!(0);
    run.events.swap(locked, locked + 1);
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
    assert_ne!(states(&run.report()), [("one", Valid), ("two", Valid)]);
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
        // The file agrees with one of them.
        for (is_first, state) in [(true, Contradictory), (false, Doubtful)] {
            let mut run = recorded();
            let mut lines = run.events.iter_mut();
            let is_it = |event: &&mut Value| event["event"] == "acknowledgement";
            let line = if is_first {
                lines.find(is_it)
            } else {
                lines.rfind(is_it)
            };
            line.unwrap()[key] = json!(77);
            assert_contradicts(&run.report(), state, &(key, is_first));
        }
    }
}

/// Log and file have a zero for a time that never came.
#[test]
fn an_output_that_was_not_switched_back_has_no_time() {
    for (is_in_file, state) in [(true, Invalid), (false, Contradictory)] {
        let mut run = Run::start();
        run.record("one", End::Invalid);
        run.stop();
        for line in &mut run.events {
            if line["event"] == "acknowledgement" {
                line["low_started_ns"] = json!(0);
                line["low_completed_ns"] = json!(0);
            }
        }
        if is_in_file {
            let content = fs::read(run.file("one.h5")).unwrap();
            let content = changed(&content, |video| {
                let recording = video.group("recording").unwrap();
                let trigger = recording.group("recording_trigger").unwrap();
                number(&trigger, "acknowledgement_low_started_ns", 0);
                number(&trigger, "acknowledgement_low_completed_ns", 0);
            });
            run.write("one.h5", &content);
        }
        let report = run.report();
        assert_eq!(states(&report), [("one", state)]);
        assert_eq!(report.has_errors(), !is_in_file, "{:?}", report.errors());
    }
}

/// The recorder repeats no line about the end of the pulse.
#[test]
fn a_second_end_of_an_acknowledgement_has_the_same_times() {
    for (key, value) in [("low_completed_ns", json!(77)), ("failure", json!("late"))] {
        let mut run = recorded();
        let mut lines = run.events.iter();
        let line = lines.rposition(|event| event["event"] == "acknowledgement");
        let mut again = run.events[line.unwrap()].clone();
        again[key] = value;
        run.events.insert(line.unwrap() + 1, again);
        let report = run.report();
        let sentence = "tells another acknowledgement than a line before it";
        assert!(report.errors().iter().any(|one| one.ends_with(sentence)));
    }
}

#[test]
fn a_second_capture_cannot_replace_the_frame_counts() {
    let other = json!({"frame_counts": {"SYN-A": 5, "SYN-C": 4}});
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
    // The other recordings are not concerned.
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.about("one", "capture-complete", other);
    run.record("two", End::Valid);
    run.stop();
    assert_eq!(
        states(&run.report()),
        [("one", Contradictory), ("two", Valid)]
    );
}

#[test]
fn an_interrupted_capture_has_the_frame_counts_of_its_other_lines() {
    let mut run = Run::start();
    run.record("one", End::Incomplete);
    run.stop();
    assert_eq!(states(&run.report()), [("one", Incomplete)]);
    let place = |name: &str| {
        let mut events = run.events.iter();
        events.position(|event| event["event"] == name).unwrap()
    };
    let interrupted = place("segment-incomplete");
    let mut again = run.events[interrupted].clone();
    again["frame_counts"] = json!({"SYN-A": 1, "SYN-C": 1});
    run.events.insert(interrupted + 1, again);
    assert_contradicts(&run.report(), Contradictory, &"frame_counts");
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

    // Nobody could read the counters before the hand-over.
    let mut run = handovers(None);
    run.record("three", End::Valid);
    let mut after = handed_over(&Value::Null, &json!(1));
    after["transport_counters_before"] = Value::Null;
    run.about("three", "publication-continuity", after);
    run.stop();
    assert_eq!(states(&run.report())[2], ("three", Doubtful));

    // Only the end of the acquisition tells of it.
    let mut run = handovers(None);
    run.stop_acquisition()["transport_counters"] = json!({"SYN-C": transport(1)["after"]});
    run.shut_down();
    let report = run.report();
    assert_eq!(states(&report), [("one", Doubtful), ("two", Doubtful)]);
    assert_eq!(report.outcome(), Outcome::Doubtful);
}

/// The rise before the fault can be older than the successful reading.
#[test]
fn a_fault_begins_with_the_values_that_were_known() {
    for (before, state) in [(0, Valid), (2, Doubtful)] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        let none = json!(0);
        run.about("one", "publication-continuity", handed_over(&none, &none));
        read_counters(&mut run, Value::Null, &[]);
        let mut fault = transport(1);
        fault["camera_id"] = json!("SYN-C");
        fault["before"]["overflow_count"] = json!(before);
        fault["after"]["overflow_count"] = json!(before + 1);
        run.event("integrity-fault", fault);
        run.stop();
        assert_eq!(states(&run.report()), [("one", state)], "{before}");
    }
}

/// Such a reading does not prove that the counter was still the same.
#[test]
fn a_reading_without_the_counter_ends_no_doubt() {
    type Change = fn(&mut Value);
    let cases: [(Change, _); 3] = [
        (|_| {}, Valid),
        (
            |reading| reading["unavailable"]["SYN-C"] = json!(["new_count"]),
            Doubtful,
        ),
        (
            |reading| {
                reading["unavailable_reasons"] = json!({"SYN-C": {"overflow_count": "no answer"}});
            },
            Doubtful,
        ),
    ];
    for (index, (change, state)) in cases.into_iter().enumerate() {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.wait(1_000_000_000);
        change(run.read_counters());
        let mut fault = transport(1);
        fault["camera_id"] = json!("SYN-C");
        run.event("integrity-fault", fault);
        run.stop();
        assert_eq!(states(&run.report()), [("one", state)], "{index}");
    }
}

/// The counters after it can still be those of the cameras before the start.
#[test]
fn a_recording_can_be_handed_over_in_the_next_acquisition() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.recover();
    let late = handed_over(&json!(3), &json!(3));
    run.about("one", "publication-continuity", late)["capture_acquisition_index"] = json!(1);
    let stopped = event(&mut run, "acquisition-stopped");
    stopped["transport_counters"]["SYN-A"]["overflow_count"] = json!(7);
    stopped["transport_counters"]["SYN-C"]["overflow_count"] = json!(3);
    run.record("two", End::Valid);
    let none = json!(0);
    run.about("two", "publication-continuity", handed_over(&none, &none));
    run.stop();
    let report = run.report();
    assert_eq!(states(&report), [("one", Valid), ("two", Valid)]);
    assert!(!report.warnings().iter().any(|one| one.contains("overflow")));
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

/// The end of the acquisition repeats its faults.
#[test]
fn a_repeated_fault_can_have_other_words() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.event("integrity-fault", correspondence(41));
    skipped(&mut run, "SYN-C", 1);
    run.stop();
    assert_eq!(states(&run.report()), [("one", Valid)]);
    let stopped = event(&mut run, "acquisition-stopped");
    stopped["integrity_faults"][0]["reason"] = json!("SYN-C was late");
    assert_eq!(states(&run.report()), [("one", Valid)]);
}

/// The reason is nearly all that a log has of such a fault.
#[test]
fn a_fault_without_other_facts_is_known_by_its_reason() {
    let absent = json!({"kind": "missing-group-member", "reason": "synthetic",
        "expected": ["SYN-A", "SYN-C"], "observed": ["SYN-A"]});
    let invalid = json!({"kind": "invalid-observation", "reason": "synthetic"});
    for fault in [acquisition_error(), invalid, absent] {
        for (reason, state) in [("synthetic", Valid), ("another one", Doubtful)] {
            let mut run = Run::start();
            run.record("one", End::Valid);
            run.event("integrity-fault", fault.clone());
            let mut again = fault.clone();
            again["reason"] = json!(reason);
            let faults = &mut run.stop_acquisition()["integrity_faults"];
            faults.as_array_mut().unwrap().push(again);
            run.shut_down();
            let report = run.report();
            assert_eq!(states(&report), [("one", state)], "{fault} {reason}");
        }
    }
}

/// The place of a line tells which recordings a fault concerns.
/// Two threads can write lines in another order than their times, so this is no
/// contradiction. But only a later time tells that something came later.
#[test]
fn a_fault_or_a_reading_with_an_earlier_time_does_not_spare_a_recording() {
    let place = |run: &Run, name: &str| {
        let mut events = run.events.iter();
        events.rposition(|event| event["event"] == name).unwrap()
    };
    let lost = json!({"phase": "observed", "camera_id": "SYN-A", "frame_id": 7,
        "timestamp_ns": null, "status": "dropped", "source": "framegrabber_sdk",
        "error_code": null, "error_description": null});
    for (fault, name) in [
        (correspondence(41), "integrity-fault"),
        (transport(1), "integrity-counters"),
        (lost, "frame-loss"),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.record("two", End::Valid);
        read_counters(&mut run, Value::Null, &[]);
        let is_loss = fault["phase"] == "observed";
        let event = if is_loss {
            "frame-loss"
        } else {
            "integrity-fault"
        };
        run.event(event, fault);
        run.stop();
        let report = run.report();
        assert_eq!(states(&report), [("one", Valid), ("two", Valid)], "{name}");
        // The capture of the second recording ended after it.
        let (ended, late) = (place(&run, "capture-complete"), place(&run, name));
        let ended = run.events[ended]["monotonic_ns"].as_u64().unwrap();
        run.events[late]["monotonic_ns"] = json!(ended);
        let report = run.report();
        assert_eq!(states(&report), [("one", Valid), ("two", Valid)], "{name}");
        run.events[late]["monotonic_ns"] = json!(ended - 1);
        let report = run.report();
        let expected = [("one", Valid), ("two", Doubtful)];
        assert_eq!(states(&report), expected, "{name}");
        assert_eq!(report.outcome(), Outcome::Doubtful, "{name}");
    }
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

#[test]
fn a_recording_of_another_run_raises_doubt_about_all() {
    let mut run = Run::start();
    for name in ["one", "two", "three"] {
        run.record(name, End::Valid);
    }
    run.stop();
    let mut log = run.log();
    for name in ["two", "three"] {
        log = log.replace(&id(name), &format!("/elsewhere/{name}.h5"));
    }
    run.write("runtime.jsonl", log.as_bytes());
    let report = RunReport::new(run.path());
    assert_eq!(states(&report)[0], ("one", Doubtful));
    // The first line that shows it is enough.
    let about = |text: &&String| text.contains("another run directory");
    let errors: Vec<_> = report.errors().iter().filter(about).collect();
    let line = log.lines().position(|line| line.contains("elsewhere"));
    let start = format!("Line {} of the log", line.unwrap() + 1);
    assert!(
        errors.iter().any(|error| error.starts_with(&start)),
        "{errors:?}"
    );
    let lines = |text: &&&String| text.starts_with("Line ");
    assert_eq!(errors.iter().filter(lines).count(), 1, "{errors:?}");
}

#[test]
fn the_size_of_the_images_is_the_one_that_was_written() {
    for bytes in [0, 12_509, 12_511] {
        let mut run = recorded();
        event(&mut run, "writer-complete")["uncompressed_bytes"] = json!(bytes);
        let report = run.report();
        assert_contradicts(&report, Contradictory, &bytes);
        let reason = report.requests()[0].reason.as_deref().unwrap();
        assert!(
            reason.contains("uncompressed_bytes is 12510 in"),
            "{reason}"
        );
    }
}

/// The settings and the first request of an acquisition name its route.
#[test]
fn a_request_has_the_route_of_its_acquisition() {
    let mut run = recorded();
    run.events
        .retain(|event| event["event"] != "acknowledgement-startup");
    assert_contradicts(&run.report(), Doubtful, &"no route");

    let mut run = recorded();
    event(&mut run, "acknowledgement-startup")["details"]["input_bias"] = json!("pull-down");
    assert_contradicts(&run.report(), Contradictory, &"details");

    let mut run = recorded();
    let same = route(true, true);
    event(&mut run, "request")["acknowledgement_route_startup"] = same;
    assert_eq!(run.report().outcome(), Outcome::Complete);

    // A new acquisition announces it again.
    let mut run = Run::start();
    run.recover();
    run.record("one", End::Valid);
    run.stop();
    let is_it = |event: &Value| event["event"] == "acknowledgement-startup";
    let second = run.events.iter().rposition(is_it).unwrap();
    run.events.remove(second);
    assert_contradicts(&run.report(), Doubtful, &"first acquisition");
}

#[test]
fn a_damaged_line_can_have_told_the_route() {
    let run = recorded();
    let log = run.log();
    let log = log.replacen("\"acknowledgement-startup\"", "acknowledgement-startup", 1);
    run.write("runtime.jsonl", log.as_bytes());
    let report = RunReport::new(run.path());
    assert_eq!(report.outcome(), Outcome::Unknown);
    let mut errors = report.errors().iter();
    assert!(!errors.any(|one| one.contains("acknowledgement route")));
}

/// The writer leaves out what does not fit into a recording.
#[test]
fn a_recording_can_lack_the_details_of_a_long_route() {
    let mut run = recorded();
    event(&mut run, "acknowledgement-startup")["details"]["adapter"] = json!("x".repeat(70_000));
    let content = fs::read(run.file("one.h5")).unwrap();
    let content = changed(&content, |video| {
        let recording = video.group("recording").unwrap();
        let trigger = recording.group("recording_trigger").unwrap();
        let omitted = "{\"omitted_bytes\":70140}";
        text(&trigger, "acknowledgement_route_startup_json", omitted);
    });
    run.write("one.h5", &content);
    let report = run.report();
    assert_eq!(states(&report), [("one", Valid)]);
    assert!(!report.has_errors(), "{:?}", report.errors());
}

/// The time of a reading counts, not the place of its line.
#[test]
fn a_reading_after_a_fault_spares_no_recording() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.event("integrity-fault", transport(1));
    run.read_counters();
    let count = run.events.len();
    run.events.swap(count - 2, count - 1);
    run.stop();
    assert_eq!(states(&run.report()), [("one", Doubtful)]);
}

#[test]
fn an_increment_only_explains_a_rise_of_the_same_size() {
    for (before, increment) in [(Value::Null, 1), (Value::Null, 5), (json!(0), 1)] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.about(
            "one",
            "publication-continuity",
            handed_over(&json!(0), &json!(0)),
        );
        run.read_counters();
        let mut fault = transport(increment);
        fault["camera_id"] = json!("SYN-C");
        fault["before"]["overflow_count"] = before.clone();
        fault["after"]["overflow_count"] = json!(5);
        run.event("integrity-fault", fault);
        run.stop();
        let report = run.report();
        assert_eq!(states(&report), [("one", Doubtful)], "{before} {increment}");
        assert!(report.has_errors(), "{before} {increment}");
    }
}

/// A wrong period turns a usual interval into a skipped Frame Trigger, which
/// would explain a missing one.
#[test]
fn the_period_of_a_fault_is_that_of_the_applied_rate() {
    for (period, is_same) in [
        (10_000_000, true),
        (10_000_001, true),
        (9_999_998, true),
        (10_000_010, false),
        (5_000_000, false),
        (20_000_000, false),
        (0, false),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        let mut fault = correspondence(41);
        fault["frame_period_ns"] = json!(period);
        run.event("integrity-fault", fault);
        skipped(&mut run, if is_same { "SYN-C" } else { "SYN-A" }, 1);
        run.stop();
        let report = run.report();
        if is_same {
            assert_eq!(states(&report), [("one", Valid)], "{period}");
            assert!(!report.has_errors(), "{period}");
        } else {
            assert_contradicts(&report, Doubtful, &period);
        }
    }
}

/// The recorder counts from the start of the cameras.
#[test]
fn what_was_counted_does_not_disappear() {
    for (first, last, is_possible) in [
        (json!({"frame_id_gaps": 1}), json!({}), false),
        (json!({"nonmonotonic_timestamps": 2}), json!({}), false),
        (json!({"stall_count": 2}), json!({"stall_count": 1}), false),
        (json!({"observed_frames": 901}), json!({}), false),
        (json!({"observed_frames": 900}), json!({}), true),
        (json!({"stall_count": 2}), json!({"stall_count": 2}), true),
        // These are about the last moments only.
        (json!({"sustained_drift": true}), json!({}), true),
        (json!({"longest_interval_ns": 90_000_000}), json!({}), true),
    ] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        run.event("camera-timing", json!({"cameras": timing(&first)}));
        let mut last = last;
        last["observed_frames"] = json!(900);
        run.stop_acquisition()["camera_timing"] = timing(&last);
        run.shut_down();
        let report = run.report();
        if is_possible {
            assert_eq!(states(&report), [("one", Valid)], "{first}");
            assert!(!report.has_errors(), "{first}");
        } else {
            assert_contradicts(&report, Doubtful, &first);
        }
    }
}

/// The end of the acquisition can leave out the times of a camera.
#[test]
fn a_gap_that_only_an_earlier_line_counts_needs_a_line_of_its_own_too() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    let cameras = timing(&json!({"frame_id_gaps": 1}));
    run.event("camera-timing", json!({"cameras": cameras}));
    assert_contradicts(&run.report(), Doubtful, &"gap before the log ends");
    run.stop();
    assert_contradicts(&run.report(), Doubtful, &"gap");
}

/// The cameras count from zero after they were started again.
#[test]
fn counts_begin_again_with_a_new_start() {
    for is_recovery in [false, true] {
        let mut run = Run::start();
        run.record("one", End::Valid);
        let cameras = timing(&json!({"stall_count": 3, "observed_frames": 5000}));
        run.event("camera-timing", json!({"cameras": cameras}));
        if !is_recovery {
            run.tune();
        } else {
            run.recover();
            // The end of the first acquisition counts more, too.
            let mut events = run.events.iter_mut();
            let stopped = events.find(|one| one["event"] == "acquisition-stopped");
            stopped.unwrap()["observed_counts"] = json!({"SYN-A": 5000, "SYN-C": 5000});
        }
        let cameras = timing(&json!({"observed_frames": 3}));
        run.event("camera-timing", json!({"cameras": cameras}));
        let stopped = run.stop_acquisition();
        stopped["camera_timing"] = timing(&json!({"observed_frames": 4}));
        stopped["observed_counts"] = json!({"SYN-A": 4, "SYN-C": 4});
        run.shut_down();
        let report = run.report();
        assert_eq!(states(&report), [("one", Valid)], "{}", report.text());
        assert!(!report.has_errors(), "{}", report.text());
    }
}

#[test]
fn an_acquisition_has_at_least_the_images_of_each_recording() {
    for (count, is_possible) in [(4, false), (5, true)] {
        let mut run = recorded();
        event(&mut run, "acquisition-stopped")["observed_counts"] =
            json!({"SYN-A": count, "SYN-C": count});
        let report = run.report();
        if is_possible {
            assert_eq!(report.outcome(), Outcome::Complete);
        } else {
            assert_contradicts(&report, Doubtful, &count);
        }
    }
}

/// The log itself holds no settings, and neither does a recording.
#[test]
fn only_a_file_with_settings_stands_for_the_settings() {
    for name in [
        "runtime.jsonl",
        "one.h5",
        "effective-session-0009.toml.incomplete",
    ] {
        let mut run = recorded();
        run.remove("effective-session.toml");
        if name.ends_with(".incomplete") {
            run.write(name, settings(0).toml.as_bytes());
        }
        event(&mut run, "startup")["effective_configuration_path"] = json!(format!("{RUN}/{name}"));
        let report = run.report();
        assert!(report.has_errors(), "{name}");
        assert_eq!(report.outcome(), Outcome::Inconsistent, "{name}");
    }
}

#[test]
fn only_the_follower_of_a_generator_need_not_count_its_events() {
    let missed = "frame_trigger_missed_count";
    for (missing, reasons) in [
        (json!([]), json!({"overflow_count": "read failed"})),
        (json!([missed]), json!({})),
        (json!([missed]), json!({missed: ""})),
        (json!([missed]), json!({missed: "read failed"})),
        (
            json!([missed]),
            json!({missed: FOLLOWS.trim_start_matches("CXP ")}),
        ),
        (
            json!([missed]),
            json!({missed: FOLLOWS.replace("another", "no")}),
        ),
        (
            json!([missed]),
            json!({missed: format!("{FOLLOWS}: read failed")}),
        ),
        (json!([]), json!({missed: "read failed"})),
        (
            json!(["overflow_count"]),
            json!({"overflow_count": FOLLOWS}),
        ),
    ] {
        let mut run = recorded();
        let reading = event(&mut run, "integrity-counters");
        reading["unavailable"]["SYN-C"] = missing.clone();
        reading["unavailable_reasons"] = json!({"SYN-C": reasons});
        let report = run.report();
        assert_eq!(report.outcome(), Outcome::Explained, "{missing} {reasons}");
    }
    let mut run = recorded();
    event(&mut run, "integrity-counters")["unavailable_reasons"] =
        json!({"SYN-X": {"overflow_count": "read failed"}});
    assert_ne!(run.report().outcome(), Outcome::Complete);
}

/// A reason belongs to a value that is missing.
#[test]
fn a_counter_with_a_value_and_a_reason_against_it_is_not_known() {
    let mut run = recorded();
    let counters = &mut event(&mut run, "acquisition-stopped")["transport_counters"]["SYN-C"];
    counters["unavailable_reasons"] = json!({"overflow_count": "read failed"});
    assert_eq!(run.report().outcome(), Outcome::Explained);
}

#[test]
fn explicit_restarts_keep_each_recording_with_its_own_settings_and_acquisition() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.tune_with_restarts();
    run.record("two", End::Valid);
    run.stop();
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Complete, "{}", report.text());
    assert_eq!(states(&report), [("one", Valid), ("two", Valid)]);
    let log = run.events.clone();
    for (name, field, wrong) in [
        ("tuning-unlocked", "explicit_restarts", json!(false)),
        (
            "tuning-restarting",
            "acknowledgement_output",
            json!("unknown"),
        ),
        ("configuration-applied", "configuration_revision", json!(2)),
        (
            "configuration-applied",
            "configuration_sha256",
            json!("other"),
        ),
    ] {
        run.events.clone_from(&log);
        event(&mut run, name)[field] = wrong;
        let report = run.report();
        assert!(report.has_errors(), "{name} {field}");
        assert_ne!(states(&report)[1].1, Valid, "{name} {field}");
    }
    run.events = log;
    let index = run
        .events
        .iter()
        .rposition(|line| line["event"] == "hardware-configuration")
        .unwrap();
    run.events.remove(index);
    let report = run.report();
    assert_ne!(states(&report)[1].1, Valid);
    assert!(report.has_errors());
}

#[test]
fn an_explicit_unlock_keeps_counter_evidence_before_the_first_restart() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.about(
        "one",
        "publication-continuity",
        handed_over(&json!(5), &json!(5)),
    );
    run.tune_with_restarts();
    run.record("two", End::Valid);
    run.stop();
    event(&mut run, "acquisition-stopped")["transport_counters"]["SYN-C"]["overflow_count"] =
        json!(0);
    let report = run.report();
    assert_eq!(
        states(&report),
        [("one", Doubtful), ("two", Valid)],
        "{}",
        report.text()
    );
}

#[test]
fn the_read_back_rate_still_applies_while_admission_is_closed() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.tune_with_restarts();
    run.stop();
    let mut stops = run
        .events
        .iter_mut()
        .filter(|line| line["event"] == "acquisition-stopped");
    stops.nth(1).unwrap()["camera_timing"] = timing(&json!({"configured_rate_hz": 33.0}));
    assert_contradicts(&run.report(), Doubtful, &"configured_rate_hz");
}

fn roi_context() -> Run {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.event("tuning-unlocked", json!({"explicit_restarts": true}));
    run.restart_for_tuning();
    run.event("front-gpio-startup", route(true, true)["details"].clone());
    let mut temporary: Value = serde_json::from_str(&settings(0).json).unwrap();
    temporary["hardware"]["frame_rate_hz"] = json!(25.0);
    temporary["camera1"]["roi"] = json!([0, 0, 1920, 1080]);
    run.event(
        "tuning-roi-context",
        json!({"camera_id": "SYN-A", "temporary_configuration": temporary}),
    );
    run.tuning_hardware();
    run
}

#[test]
fn roi_context_has_its_own_timing_but_no_recording_revision() {
    let mut run = roi_context();
    // The stop counts 900 observed frames per camera.
    let preview = timing(
        &json!({"configured_rate_hz": 25.0, "observed_rate_hz": 25.0,
        "segment_rate_hz": 25.0, "longest_interval_ns": 40_100_000, "observed_frames": 900}),
    );
    run.event("camera-timing", json!({"cameras": preview}));
    run.restart_for_tuning();
    let stop = run.events.len() - 2;
    run.events[stop]["camera_timing"] = preview;
    run.announce_startup();
    run.tuning_hardware();
    let restored = timing(&json!({"observed_frames": 900}));
    run.event("camera-timing", json!({"cameras": restored}));
    run.stop_acquisition()["camera_timing"] = restored;
    run.shut_down();

    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Complete, "{}", report.text());
    assert_eq!(states(&report), [("one", Valid)]);
    let revisions = &document(&report)["runtime"]["configuration_revisions"];
    assert_eq!(revisions.as_array().unwrap().len(), 1);
    assert_eq!(revisions[0]["fps"], 100.0);
    let valid = run.events.clone();
    for (name, acquisition, field, wrong) in [
        ("camera-timing", 2, "cameras", 100.0),
        ("acquisition-stopped", 2, "camera_timing", 100.0),
        ("camera-timing", 3, "cameras", 25.0),
        ("acquisition-stopped", 3, "camera_timing", 25.0),
    ] {
        run.events.clone_from(&valid);
        let line = run
            .events
            .iter_mut()
            .find(|line| line["event"] == name && line["acquisition_index"] == acquisition)
            .unwrap();
        line[field]["SYN-A"]["configured_rate_hz"] = json!(wrong);
        assert_contradicts(&run.report(), Doubtful, &(name, acquisition));
    }
}

#[test]
fn recovery_after_roi_context_uses_the_committed_rate_again() {
    let mut run = roi_context();
    run.recover();
    // Recovery during editing restores the cameras and leaves the gate shut.
    assert_eq!(run.events.pop().unwrap()["state"], "armed");
    let complete = event(&mut run, "recovery-complete");
    complete["trigger_gate_open"] = json!(false);
    complete["trigger_eligible"] = json!(false);
    run.event("camera-timing", json!({"cameras": timing(&json!({}))}));
    run.stop();
    let report = run.report();
    assert!(!report.has_errors(), "{}", report.text());
    event(&mut run, "camera-timing")["cameras"] = timing(&json!({"configured_rate_hz": 25.0}));
    assert!(run.report().has_errors());
}
