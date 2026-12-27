//! Facts that a session tells in more than one place, and not the same.

use crate::run::*;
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
        // No file has it.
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
    // Only the settings file has the same value.
    let mut run = recorded();
    event(&mut run, "startup")["resolved_configuration"]["camera"]["gain_db"] = json!(2.5);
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
