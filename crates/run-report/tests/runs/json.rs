//! The JSON report as scripts read it.

use crate::{doubts::correspondence, run::*};
use serde_json::{Value, json};
use std::{collections::BTreeSet, fs, path::Path};

/// Objects whose keys are words of the session.
const WITH_FREE_KEYS: [&str; 7] = [
    "summary.request_states",
    "summary.publication_counts",
    "runtime.event_counts",
    "runtime.unknown_events",
    "runtime.request_decisions",
    "runtime.request_sources",
    "runtime.camera_faults",
];

/// Adds the keys of an object, and those of the objects in it, as one path each.
fn keys(value: &Value, path: &str, found: &mut BTreeSet<String>) {
    match value {
        Value::Object(object) if !WITH_FREE_KEYS.contains(&path) => {
            for (key, value) in object {
                let path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                keys(value, &path, found);
                found.insert(path);
            }
        }
        Value::Array(items) => {
            for item in items {
                keys(item, path, found);
            }
        }
        _ => {}
    }
}

/// Each object with its keys. Indented lines continue the one before.
const KEYS: &str = "
report: artifacts changed_during_inspection errors errors_omitted has_errors kind metadata_only
    other_files outcome path report_format_version requests runtime summary warnings
    warnings_omitted
summary: accepted_count aliases_count artifact_count artifact_list_complete
    capture_complete_count discovered_artifact_count hardware_ids inspection_error_count
    invalid_count publication_counts rejected_count request_states request_states_final
    stored_frame_count
    stored_frame_count_complete total_size_bytes uninspected_artifact_count valid_count
    validity_unavailable_count
requests: accepted capture_acquisition_index configuration_revision configured_input
    detected_ns event_id file line logged_cause logged_result path reason source state
artifacts: camera_list_complete cameras condition configuration error_count event_id
    name path problem published recording role second_name_of size_bytes warning_count
artifacts.cameras: frame_count hardware_id
artifacts.configuration: configuration_revision configuration_sha256 fps
    post_trigger_frames pre_trigger_frames requested_configuration_sha256
artifacts.recording: capture_complete completion_state event_id failure_cause valid
other_files: configuration_revision name path problem role size_bytes state
runtime: available camera_faults configuration_revisions event_count event_counts
    failures failures_omitted first_monotonic_ns invalid_lines last_monotonic_ns path
    request_decisions request_sources session_end_known session_end_unknown_reason
    shutdown shutdown_observed size_bytes unknown_events unsupported_event_version
runtime.shutdown: acknowledgement_output frame_triggers_stopped outstanding_segments
    summary
runtime.shutdown.summary: accepted incomplete publication_failures rejected
    saved_invalid saved_valid
runtime.configuration_revisions: configuration_revision configuration_sha256 fps
    post_trigger_frames pre_trigger_frames requested_configuration_sha256
runtime.failures: acquisition_index camera_ids count event event_id kind last_line
    last_monotonic_ns line message monotonic_ns
runtime.failures_omitted: camera_ids can_be_fewer count event kind last_line last_monotonic_ns
";

/// Scripts depend on the keys. Who changes this list also has to change the
/// version, unless a key is only added.
#[test]
fn version_2_has_these_keys() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.event("integrity-fault", correspondence(41));
    for number in 0..40 {
        run.event("lifecycle", json!({"state": format!("unknown-{number}")}));
    }
    run.write("broken.h5", b"synthetic");
    run.write("note.txt", b"synthetic");
    run.tune();
    run.remove("effective-session-0001.toml");
    fs::create_dir(run.file("effective-session-0001.toml")).unwrap();
    run.stop();
    let report = document(&run.report());
    assert_eq!(report["report_format_version"], 2);
    let mut found = BTreeSet::new();
    keys(&report, "", &mut found);
    let mut object = "";
    let mut expected = BTreeSet::new();
    for word in KEYS.split_whitespace() {
        match word.strip_suffix(':') {
            Some("report") => object = "",
            Some(name) => object = name,
            None if object.is_empty() => _ = expected.insert(word.to_owned()),
            None => _ = expected.insert(format!("{object}.{word}")),
        }
    }
    let new: Vec<_> = found.difference(&expected).collect();
    let gone: Vec<_> = expected.difference(&found).collect();
    assert!(
        new.is_empty() && gone.is_empty(),
        "new {new:?}, gone {gone:?}"
    );
}

#[test]
fn every_path_opens_its_file() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.record("two", End::Incomplete);
    run.accept("three");
    run.stop();
    let report = document(&run.report());
    let read = |value: &Value| fs::read(value.as_str().unwrap()).unwrap();
    let on_disk = |name: &str| fs::read(run.file(name)).unwrap();
    assert!(Path::new(report["path"].as_str().unwrap()).is_absolute());
    assert_eq!(read(&report["runtime"]["path"]), on_disk("runtime.jsonl"));
    assert_eq!(read(&report["requests"][0]["path"]), on_disk("one.h5"));
    let two = &report["requests"][1];
    assert_eq!(two["file"], "two.incomplete.h5");
    assert_eq!(read(&two["path"]), on_disk("two.incomplete.h5"));
    assert_eq!(report["requests"][2]["path"], Value::Null);
    for list in ["artifacts", "other_files"] {
        let files = report[list].as_array().unwrap();
        assert_eq!(files.len(), 2, "{list}");
        for file in files {
            assert_eq!(read(&file["path"]), on_disk(file["name"].as_str().unwrap()));
        }
    }
}

/// The shown name has a replacement character, which could be another file.
#[cfg(target_os = "linux")]
#[test]
fn a_name_that_is_no_unicode_has_no_path() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.stop();
    let name = |bytes| run.path().join(OsStr::from_bytes(bytes));
    fs::rename(run.file("one.h5"), name(b"one\xff.h5")).unwrap();
    fs::write(name(b"note\xff"), b"synthetic").unwrap();
    let report = document(&run.report());
    assert_eq!(report["requests"][0]["file"], "one\u{fffd}.h5");
    assert_eq!(report["requests"][0]["path"], Value::Null);
    assert_eq!(report["artifacts"][0]["path"], Value::Null);
    let others = report["other_files"].as_array().unwrap();
    let note = others.iter().find(|file| file["name"] == "note\u{fffd}");
    assert_eq!(note.unwrap()["path"], Value::Null);
}

/// The counts are about files. What the report makes of them is in the states.
#[cfg(unix)] // Elsewhere the second name counts as another file.
#[test]
fn the_summary_counts_what_the_files_say_of_themselves() {
    use cam_recorder_run_report::RequestState::*;
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.record("two", End::Valid);
    run.record("three", End::Invalid);
    crate::doubts::skipped(&mut run, "SYN-C", 1);
    run.recover();
    run.record("four", End::Incomplete);
    run.write("broken.h5", b"synthetic");
    run.stop();
    fs::hard_link(run.file("one.h5"), run.file("second.h5")).unwrap();
    let report = run.report();
    let states: Vec<_> = states(&report).iter().map(|(_, state)| *state).collect();
    assert_eq!(states, [Doubtful, Doubtful, Invalid, Incomplete]);
    let summary = &document(&report)["summary"];
    let counts = ["valid_count", "invalid_count", "validity_unavailable_count"];
    assert_eq!(
        counts.map(|name| summary[name].as_u64().unwrap()),
        [2, 2, 1]
    );
    assert_eq!(summary["artifact_count"], 5);
}

#[test]
fn a_failure_has_its_first_and_last_time() {
    let mut run = Run::start();
    for _ in 0..3 {
        run.wait(990);
        run.event(
            "failure",
            json!({"error_type": "io", "message": "synthetic"}),
        );
    }
    run.stop();
    let failure = &document(&run.report())["runtime"]["failures"][0];
    let keys = [
        "line",
        "monotonic_ns",
        "last_line",
        "last_monotonic_ns",
        "count",
    ];
    assert_eq!(
        keys.map(|key| failure[key].as_u64().unwrap()),
        [5, 2040, 7, 4040, 3]
    );
}

/// An explained run can have an error or none.
#[test]
fn a_script_can_read_whether_there_are_errors() {
    for (end, has_errors) in [
        (End::Valid, false),
        (End::Invalid, false),
        (End::Failed, true),
    ] {
        let mut run = Run::start();
        run.record("one", end);
        run.stop();
        let report = run.report();
        assert_eq!(report.has_errors(), has_errors, "{end:?}");
        assert_eq!(document(&report)["has_errors"], json!(has_errors));
    }
}

/// Both requests are judged, but there is only one recording.
#[cfg(unix)]
#[test]
fn a_file_with_the_names_of_two_requests_counts_once() {
    use cam_recorder_run_report::RequestState::*;
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.record("two", End::Valid);
    run.stop();
    run.remove("two.h5");
    fs::hard_link(run.file("one.h5"), run.file("two.h5")).unwrap();
    let report = run.report();
    assert_eq!(states(&report), [("one", Valid), ("two", Replaced)]);
    let document = document(&report);
    let summary = &document["summary"];
    for (key, count) in [
        ("discovered_artifact_count", 2),
        ("artifact_count", 1),
        ("aliases_count", 1),
        ("valid_count", 1),
        ("stored_frame_count", 10),
    ] {
        assert_eq!(summary[key], json!(count), "{key}");
    }
    assert_eq!(document["artifacts"][0]["second_name_of"], json!(null));
    assert_eq!(document["artifacts"][1]["second_name_of"], json!("one.h5"));
}

/// JSON readers keep only one of two values with the same key.
#[test]
fn a_word_that_is_called_others_does_not_replace_the_other_ones() {
    let mut run = Run::start();
    for name in ["others", "other", "others", &"x".repeat(513)] {
        run.event(name, json!({}));
    }
    run.stop();
    let report = run.report();
    let counts = &document(&report)["runtime"]["unknown_events"];
    assert_eq!(*counts, json!({"other": 1, "others": 3}));
}
