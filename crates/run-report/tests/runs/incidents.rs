//! What the report shows of the things that went wrong.

use crate::{
    doubts::{SECOND_NS, correspondence, skipped, timing, transport},
    run::*,
};
use cam_recorder_run_report::{Incident, RunReport};
use serde_json::{Value, json};

/// The recorder writes the counts of the whole acquisition once per second.
fn stalls(run: &mut Run, stalls: u64) {
    run.wait(SECOND_NS - 10);
    let cameras = timing(&json!({"stall_count": stalls}));
    run.event("camera-timing", json!({"cameras": cameras}));
}

fn boundary_failed(run: &mut Run, number: u64) {
    run.event(
        "boundary-unavailable",
        json!({"source": "keyboard", "stage": "capture-lock", "error_type": "timeout",
            "message": format!("synthetic {number}")}),
    );
}

fn cleanup_failure(run: &mut Run, message: &str) {
    run.event(
        "cleanup-failure",
        json!({"stage": "runtime-log", "error_type": "io", "message": message}),
    );
}

pub fn of<'a>(report: &'a RunReport, event: &str) -> Vec<&'a Incident> {
    let incidents = report.incidents().iter();
    incidents.filter(|one| one.event == event).collect()
}

fn descriptions<'a>(report: &'a RunReport, event: &str) -> Vec<&'a str> {
    let found = of(report, event).into_iter();
    found.map(|one| one.description.as_str()).collect()
}

#[test]
fn an_early_stall_does_not_hide_a_later_failure() {
    let mut run = Run::start();
    for _ in 0..100 {
        stalls(&mut run, 1);
    }
    run.event("integrity-fault", correspondence(41));
    cleanup_failure(&mut run, "the output stays high");
    run.stop();
    let report = run.report();
    let [stall] = of(&report, "camera-timing")[..] else {
        panic!("{}", report.text());
    };
    assert_eq!((stall.line, stall.last_line, stall.count), (6, 105, 100));
    assert_eq!(stall.last_time.0 - stall.time.0, 99 * SECOND_NS);
    assert_eq!(stall.cameras, ["SYN-A"]);
    assert_eq!(of(&report, "cleanup-failure").len(), 1);
    assert_eq!(report.incidents().omitted().count(), 0);
    let text = report.text();
    let sentence = "From 1.000 s to 1 min 40.000 s (100 lines from 6 to 105, acquisition 1): \
                    camera-timing: camera SYN-A has irregular frames: 1 stall\n";
    assert!(text.contains(sentence), "{text}");
    assert!(text.contains("the output stays high"), "{text}");
}

#[test]
fn a_counter_that_rises_further_gets_another_entry_for_each_doubling() {
    let mut run = Run::start();
    for count in [1, 1, 2, 3, 3, 4, 7, 8] {
        stalls(&mut run, count);
    }
    run.stop();
    assert_eq!(
        descriptions(&run.report(), "camera-timing"),
        [
            "camera SYN-A has irregular frames: 1 stall",
            "camera SYN-A has irregular frames: 2 to 3 stalls",
            "camera SYN-A has irregular frames: 4 to 7 stalls",
            "camera SYN-A has irregular frames: 8 stalls",
        ]
    );
}

#[test]
fn another_irregularity_camera_or_acquisition_is_news() {
    let mut run = Run::start();
    let write = |run: &mut Run, camera: &str, changes: Value| {
        let cameras = json!({camera: timing(&changes)["SYN-A"]});
        run.event("camera-timing", json!({"cameras": cameras}));
    };
    write(&mut run, "SYN-A", json!({"stall_count": 1}));
    write(&mut run, "SYN-C", json!({"stall_count": 1}));
    write(
        &mut run,
        "SYN-A",
        json!({"stall_count": 1, "frame_id_gaps": 2}),
    );
    let all = json!({"stall_count": 1, "frame_id_gaps": 2, "sustained_drift": true});
    write(&mut run, "SYN-A", all.clone());
    // The drift comes and goes.
    write(
        &mut run,
        "SYN-A",
        json!({"stall_count": 1, "frame_id_gaps": 2}),
    );
    write(&mut run, "SYN-A", all);
    run.recover();
    write(&mut run, "SYN-A", json!({"stall_count": 1}));
    run.stop();
    let report = run.report();
    let entries = of(&report, "camera-timing").into_iter();
    let entries: Vec<_> = entries
        .map(|one| (one.acquisition.get(), &*one.cameras[0], one.count))
        .collect();
    assert_eq!(
        entries,
        [
            (1, "SYN-A", 1),
            (1, "SYN-C", 1),
            (1, "SYN-A", 1),
            (1, "SYN-A", 3),
            (2, "SYN-A", 1)
        ]
    );
    assert_eq!(
        descriptions(&report, "camera-timing")[3],
        "camera SYN-A has irregular frames: 2 gaps in the frame IDs, 1 stall, a lasting drift"
    );
}

#[test]
fn link_errors_are_information_even_when_a_recording_is_valid() {
    use cam_recorder_run_report::{Outcome, RequestState};

    let mut run = Run::start();
    run.record("one", End::Valid);
    let counters = &mut run.stop_acquisition()["transport_counters"];
    counters["SYN-A"]["raw_diagnostics"] = json!({
        "link_error_rise.Crc": 3, "link_error_rise.Other": 0,
        "link_error_rise.Unknown": null, "packet_checksum_error_count": 7
    });
    counters["SYN-C"]["raw_diagnostics"] = json!({"link_error_rise.Lost": 1});
    run.shut_down();
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Complete, "{}", report.text());
    assert_eq!(states(&report), [("one", RequestState::Valid)]);
    assert_eq!(report.incidents().by_camera().count(), 0);
    let messages = [
        "camera SYN-A counted 3 link errors (Crc)",
        "camera SYN-C counted 1 link error (Lost)",
    ];
    assert_eq!(descriptions(&report, "acquisition-stopped"), messages);
    for message in messages {
        assert!(report.text().contains(message));
        assert!(report.json(&()).contains(message));
    }
}

#[test]
fn the_same_problem_in_other_lines_is_one_entry() {
    let mut run = Run::start();
    let failed = |error: &str| json!({"error": error, "unavailable": {}, "unavailable_reasons": {}, "raw_diagnostics": {}});
    for error in ["no link", "no link", "no power", "no link"] {
        run.event("integrity-counters", failed(error));
    }
    run.stop();
    let report = run.report();
    let entries = of(&report, "integrity-counters").into_iter();
    let entries: Vec<_> = entries
        .map(|one| (one.line, one.last_line, one.count))
        .collect();
    assert_eq!(entries, [(6, 9, 3), (8, 8, 1)]);
}

/// The cameras were started again between them, so it came back.
#[test]
fn the_same_problem_in_another_acquisition_is_another_entry() {
    let mut run = Run::start();
    for _ in 0..2 {
        run.event("lifecycle", json!({"state": "unknown"}));
        run.recover();
    }
    run.stop();
    let report = run.report();
    let entries = of(&report, "lifecycle").into_iter();
    let entries: Vec<_> = entries
        .map(|one| (one.acquisition.get(), one.count))
        .collect();
    assert_eq!(entries, [(1, 1), (2, 1)]);
}

/// A session with many problems of one kind still shows the others, and tells
/// how many it does not show.
#[test]
fn no_kind_of_problem_displaces_another() {
    let mut run = Run::start();
    for number in 0..40 {
        boundary_failed(&mut run, number);
        run.event("integrity-fault", correspondence(number));
        let facts = json!({"kind": "acquisition-error", "error_type": "timeout",
            "reason": format!("reason {number}")});
        run.event("integrity-fault", facts);
        let facts = json!({"kind": format!("new-{number}"), "reason": "synthetic"});
        run.event("integrity-fault", facts);
    }
    run.event("failure", json!({"error_type": "io", "message": "the end"}));
    cleanup_failure(&mut run, "the output stays high");
    run.shut_down();
    let report = run.report();
    for (event, count) in [
        ("boundary-unavailable", 32),
        // The ones of the first kind say the same.
        ("integrity-fault", 1 + 32 + 32),
        ("failure", 1),
        ("cleanup-failure", 1),
    ] {
        assert_eq!(of(&report, event).len(), count, "{event}");
    }
    assert_eq!(of(&report, "integrity-fault")[0].count, 40);
    let text = report.text();
    let rest = [
        ("integrity-fault acquisition-error", 164, 1640),
        ("integrity-fault of an unknown kind", 165, 1650),
        ("boundary-unavailable", 162, 1620),
    ];
    let omitted = &document(&report)["runtime"]["failures_omitted"];
    for (what, last_line, after_start) in rest {
        let sentence =
            format!("Not shown: 8 more {what}, the last at 0.000 s (line {last_line})\n");
        assert!(text.contains(&sentence), "{text}");
        let mut entries = omitted.as_array().unwrap().iter();
        let entry = entries.find(|one| one["last_line"] == last_line).unwrap();
        assert_eq!(entry["count"], 8);
        assert_eq!(entry["camera_ids"], json!([]));
        assert_eq!(entry["last_monotonic_ns"], 1000 + after_start);
    }
    assert_eq!(omitted.as_array().unwrap().len(), 3);
}

/// Everything that was left out is counted once, however often it is repeated.
#[test]
fn a_repeated_problem_that_is_not_shown_counts_once() {
    let mut run = Run::start();
    for number in (0..33).chain([32, 32]) {
        boundary_failed(&mut run, number);
    }
    run.stop();
    let report = run.report();
    let omitted: Vec<_> = report.incidents().omitted().collect();
    assert_eq!(omitted.len(), 1);
    // The reader of the report still learns how long it went on.
    assert_eq!((omitted[0].count, omitted[0].last_line), (1, 40));
}

/// Two cameras can have the same trouble, one of them all the time.
#[test]
fn a_camera_does_not_displace_another_one() {
    let mut run = Run::start();
    let write = |run: &mut Run, camera: &str, stalls: u64| {
        let cameras = json!({camera: timing(&json!({"stall_count": stalls}))["SYN-A"]});
        run.event("camera-timing", json!({"cameras": cameras}));
    };
    for doublings in 0..40 {
        write(&mut run, "SYN-A", 1 << doublings);
    }
    write(&mut run, "SYN-C", 1);
    run.wait(3600 * SECOND_NS);
    // It is no news, but it still happens.
    write(&mut run, "SYN-A", 1 << 39);
    for count in 0..40 {
        skipped(&mut run, "SYN-A", 1 + count);
    }
    skipped(&mut run, "SYN-C", 1);
    run.stop();
    let report = run.report();
    for event in ["camera-timing", "integrity-fault"] {
        let entries = of(&report, event);
        let by = |camera: &str| entries.iter().filter(|one| one.cameras == [camera]).count();
        assert_eq!((by("SYN-A"), by("SYN-C")), (32, 1), "{event}");
    }
    let text = report.text();
    let sentence = "Not shown: 8 more camera-timing of camera SYN-A, the last at 1 h 0 min 0.000 s (line 47)\n";
    assert!(text.contains(sentence), "{text}");
    let sentence = "Not shown: 8 more integrity-fault skipped-frame-triggers of camera SYN-A, ";
    assert!(text.contains(sentence), "{text}");
}

#[test]
fn the_list_stays_short_however_many_cameras_a_log_names() {
    let mut run = Run::start();
    for number in 0..3000 {
        skipped(&mut run, &format!("SYN-{number}"), 1);
    }
    run.stop();
    let report = run.report();
    assert!(report.incidents().iter().count() < 200);
    let omitted = report.incidents().omitted().map(|one| one.count);
    let shown = report.incidents().iter().count() as u64;
    assert_eq!(shown + omitted.sum::<u64>(), 3000);
}

/// Such a log is damaged, but its report still has to fit into memory.
#[test]
fn the_list_stays_small_however_long_its_texts_are() {
    let mut run = Run::start();
    let long = "ü".repeat(1500);
    let mut skip = |group: u64, reason: u64| {
        let late = (0..200).map(|camera| (format!("{group}-{camera}-{long}"), json!(20_000_000)));
        let mut fault = correspondence(group);
        fault["frame_intervals_ns"] = late.collect::<serde_json::Map<_, _>>().into();
        fault["reason"] = json!(format!("{reason}-{}", "ü".repeat(20_000)));
        run.event("integrity-fault", fault);
    };
    for group in 0..70 {
        skip(group, 0);
    }
    for reason in 1..40 {
        skip(1, reason);
    }
    let report = run.report();
    let kept = of(&report, "integrity-fault");
    assert_eq!(kept.len(), 70 + 31);
    let omitted: Vec<_> = report.incidents().omitted().collect();
    assert_eq!(omitted.len(), 1);
    // Memory that is reserved counts as well.
    for incident in &kept {
        let description = &incident.description;
        assert!(description.ends_with("ü…"));
        assert!(description.capacity() <= 2 * 2048 + 3);
    }
    let kept = kept.into_iter().map(|one| &one.cameras);
    for cameras in kept.chain([&omitted[0].cameras]) {
        assert_eq!(cameras.len(), 16);
        assert!(cameras.capacity() <= 32, "{}", cameras.capacity());
        let bytes: usize = cameras.iter().map(String::capacity).sum();
        assert!(bytes <= 16 * 512, "{bytes}");
        assert!(cameras.iter().all(|camera| camera.ends_with("ü…")));
    }
}

/// The same words about another recording or camera are another problem.
#[test]
fn the_recording_and_the_camera_separate_problems() {
    let mut run = Run::start();
    let failure = json!({"error": "No space left on device"});
    run.accept("one");
    run.accept("two");
    for name in ["one", "two", "one"] {
        run.about(name, "writer-failure", failure.clone());
    }
    for camera in ["SYN-A", "SYN-C", "SYN-C"] {
        let fault = run.event("integrity-fault", transport(2));
        fault["camera_id"] = json!(camera);
    }
    let report = run.report();
    let failures = of(&report, "writer-failure").into_iter();
    let failures: Vec<_> = failures
        .map(|one| (one.recording.clone().unwrap(), one.count))
        .collect();
    assert_eq!(failures, [(id("one"), 2), (id("two"), 1)]);
    let faults = of(&report, "integrity-fault").into_iter();
    let faults: Vec<_> = faults.map(|one| (&*one.cameras[0], one.count)).collect();
    assert_eq!(faults, [("SYN-A", 1), ("SYN-C", 2)]);
    // The count of a camera has every line.
    let by_camera = report.incidents().by_camera();
    let by_camera: Vec<_> = by_camera
        .map(|(camera, kinds)| (camera, kinds.get("transport")))
        .collect();
    assert_eq!(by_camera, [("SYN-A", 1), ("SYN-C", 2)]);
}

/// The memory for conditions is limited, but a long list of one kind must not
/// turn the repeats of another one into new problems.
#[test]
fn a_repeated_problem_is_recognised_after_very_many_others() {
    let mut run = Run::start();
    for state in 0..4200 {
        run.event("lifecycle", json!({"state": format!("state-{state}")}));
    }
    for _ in 0..40 {
        cleanup_failure(&mut run, "cannot close the camera");
    }
    run.stop();
    let report = run.report();
    let closing = of(&report, "cleanup-failure");
    assert_eq!(closing.len(), 1);
    assert_eq!(closing[0].count, 40);
    let omitted: Vec<_> = report.incidents().omitted().collect();
    assert_eq!(omitted.len(), 1);
    assert_eq!((omitted[0].count, omitted[0].can_be_fewer), (4168, true));
    assert!(report.text().contains("up to 4168 more lifecycle"));
}
