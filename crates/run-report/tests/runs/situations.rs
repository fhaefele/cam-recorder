//! Files that are not what the log says, each in its own words.

use crate::run::*;
use cam_recorder_run_report::{
    Condition, FileRole, OtherRole, Outcome, RequestState::*, RunReport,
};
use serde_json::json;
use std::{collections::BTreeMap, fs, path::Path};

/// A whole run with one valid recording.
fn stored(end: End) -> Run {
    let mut run = Run::start();
    run.record("one", end);
    run.stop();
    run
}

fn reason(report: &RunReport) -> &str {
    report.requests()[0].reason.as_deref().unwrap_or("")
}

#[test]
fn a_run_with_only_valid_recordings_is_complete() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.tune();
    run.reject("writer_busy");
    run.record("two", End::Valid);
    run.stop();
    let report = run.report();
    assert_eq!(states(&report), [("one", Valid), ("two", Valid)]);
    assert_eq!(report.outcome(), Outcome::Complete);
    assert!(report.errors().is_empty() && report.warnings().is_empty());
    let report = document(&report);
    assert_eq!(report["kind"], "session");
    assert_eq!(report["report_format_version"], 2);
    assert_eq!(report["outcome"], "complete");
    assert_eq!(
        report["runtime"]["request_decisions"],
        json!({"accepted": 2, "writer_busy": 1})
    );
    assert_eq!(report["summary"]["hardware_ids"], json!(["SYN-A", "SYN-C"]));
    assert_eq!(report["requests"][1]["configuration_revision"], 1);
    assert_eq!(report["requests"][1]["capture_acquisition_index"], 1);
}

#[test]
fn a_run_with_losses_is_explained() {
    let mut run = Run::start();
    run.record("one", End::Invalid);
    run.record("two", End::Incomplete);
    run.record("three", End::Failed);
    run.stop();
    let report = run.report();
    assert_eq!(
        states(&report),
        [("one", Invalid), ("two", Incomplete), ("three", Failed)]
    );
    assert_eq!(report.outcome(), Outcome::Explained);
    // The other two say themselves that something is missing.
    assert_eq!(
        report.errors(),
        ["three.h5: failed - No space left on device; nothing of it is left"]
    );
    let reasons = report.requests().iter().map(|one| one.reason.as_deref());
    let reasons: Vec<_> = reasons.map(Option::unwrap).collect();
    assert!(reasons[0].contains("camera=SYN-C"));
    assert_eq!(
        reasons[1..],
        [
            "stopped by the operator",
            "No space left on device; nothing of it is left"
        ]
    );
}

#[test]
fn losses_that_the_files_show_are_no_error() {
    let mut run = Run::start();
    run.record("one", End::Invalid);
    run.record("two", End::Incomplete);
    run.stop();
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Explained);
    assert!(!report.has_errors(), "{:?}", report.errors());
}

/// An acceptance case of the report.
#[test]
fn an_accepted_recording_without_a_file_is_missing() {
    for end in [End::Valid, End::Invalid, End::Incomplete] {
        let run = stored(end);
        let file = if end == End::Incomplete {
            "one.incomplete.h5"
        } else {
            "one.h5"
        };
        run.remove(file);
        let report = run.report();
        assert_eq!(states(&report), [("one", Missing)]);
        assert_eq!(report.outcome(), Outcome::Inconsistent);
        assert!(report.errors()[0].starts_with("one.h5: missing - the log says"));
        assert_eq!(document(&report)["summary"]["request_states"]["missing"], 1);
    }
    // The log is whole but has no result at all.
    let mut run = Run::start();
    run.accept("one");
    run.count("publication_failures");
    run.stop();
    let report = run.report();
    assert_eq!(states(&report), [("one", Missing)]);
    assert_eq!(report.outcome(), Outcome::Inconsistent);
}

#[test]
fn a_recording_that_kept_its_unfinished_name_is_unpublished() {
    let run = stored(End::Valid);
    run.rename("one.h5", "one.incomplete.h5");
    let report = run.report();
    assert_eq!(states(&report), [("one", Unpublished)]);
    assert_eq!(report.outcome(), Outcome::Inconsistent);
}

/// The name keeps a player from showing such a recording as a finished one.
#[test]
fn an_incomplete_recording_with_a_finished_name_is_renamed() {
    let run = stored(End::Incomplete);
    run.rename("one.incomplete.h5", "one.h5");
    let report = run.report();
    assert_eq!(states(&report), [("one", Renamed)]);
    assert_eq!(report.outcome(), Outcome::Inconsistent);
    assert!(reason(&report).contains("one.h5 is the name of a finished one"));
}

/// Somebody who wants to save the images has to find the file.
#[test]
fn the_text_names_the_file_that_exists() {
    let run = stored(End::Incomplete);
    let text = run.report().text();
    assert!(
        text.contains(": one.h5 (on disk: one.incomplete.h5): incomplete"),
        "{text}"
    );
    let run = stored(End::Valid);
    let text = run.report().text();
    assert!(!text.contains("on disk"), "{text}");
}

#[test]
fn the_text_starts_with_the_facts_of_the_session() {
    let mut run = Run::start();
    run.wait(61_000_000_000);
    run.record("one", End::Valid);
    run.tune();
    run.stop();
    let report = run.report();
    let text = report.text();
    let duration = text.lines().nth(2).unwrap();
    assert!(
        duration.starts_with("  Duration: 1 min 1.000 s, from"),
        "{text}"
    );
    // The pulse width changed, which is not about the images.
    let facts = "  Cameras: SYN-A, SYN-C\n  \
                 Capture: 100 Hz; 2 frames before and 3 after each request\n  Requests: 1";
    assert!(text.contains(facts), "{text}");
}

#[test]
fn the_cameras_come_from_the_files_if_the_log_does_not_name_them() {
    let mut run = Run::start();
    run.events[1]["resolved_configuration"] = json!({});
    run.record("one", End::Valid);
    run.stop();
    let text = run.report().text();
    assert!(text.contains("\n  Cameras: SYN-A, SYN-C\n"), "{text}");
}

/// The time of the button, not of a line that was written later.
#[test]
fn the_text_tells_when_a_recording_was_requested() {
    let mut run = Run::start();
    run.accept("one");
    // The first event is at 1010 ns.
    run.events.last_mut().unwrap()["detected_ns"] = json!(61_250_001_010_u64);
    let text = run.report().text();
    assert!(
        text.contains("\n    At 1 min 1.250 s: one.h5: pending"),
        "{text}"
    );
}

#[test]
fn the_text_tells_when_the_settings_of_the_images_change() {
    let mut run = Run::start();
    run.tune();
    let mut events = run.events.iter_mut();
    let applied = events.find(|event| event["event"] == "configuration-applied");
    let applied = applied.unwrap();
    applied["resolved_configuration"]["hardware"]["frame_rate_hz"] = json!(50.5);
    applied["resolved_configuration"]["recording"]["post_trigger_frames"] = json!(8);
    run.stop();
    let text = run.report().text();
    let sentence = "\n  Capture since revision 1 of the settings: 50.5 Hz; 2 frames before and 8 \
                    after each request\n";
    assert!(text.contains(sentence), "{text}");
}

/// The images can be saved from it.
#[test]
fn a_file_that_is_left_after_a_failure_is_named() {
    let run = stored(End::Failed);
    run.store("one", End::Valid);
    run.rename("one.h5", "one.incomplete.h5");
    let report = run.report();
    assert_eq!(states(&report), [("one", Failed)]);
    assert_eq!(report.outcome(), Outcome::Explained);
    assert!(!report.has_errors());
    let text = report.text();
    let sentence = "No space left on device; one.incomplete.h5 is there and can be read";
    assert!(text.contains(sentence), "{text}");
    assert!(report.warnings()[0].contains("one.incomplete.h5"));

    run.write("one.incomplete.h5", b"synthetic");
    let report = run.report();
    assert!(reason(&report).contains("one.incomplete.h5 is there, but cannot be read"));
}

#[test]
fn a_recording_with_another_name_is_found_by_its_identity() {
    let run = stored(End::Valid);
    run.rename("one.h5", "holiday.h5");
    let report = run.report();
    assert_eq!(states(&report), [("one", Renamed)]);
    assert_eq!(report.recordings()[0].role, FileRole::OfRequest(0));
    assert_eq!(report.outcome(), Outcome::Inconsistent);
    assert!(reason(&report).contains("holiday.h5"));
}

#[test]
fn two_recordings_that_changed_places_are_both_replaced() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.record("two", End::Valid);
    run.stop();
    run.rename("one.h5", "x");
    run.rename("two.h5", "one.h5");
    run.rename("x", "two.h5");
    let report = run.report();
    assert_eq!(states(&report), [("one", Replaced), ("two", Replaced)]);
    assert!(reason(&report).ends_with("/two.h5"));
}

#[test]
fn damaged_and_unsupported_files_are_not_called_missing() {
    let run = stored(End::Valid);
    let whole = fs::read(run.file("one.h5")).unwrap();
    run.write("one.h5", &whole[..whole.len() / 2]);
    let report = run.report();
    assert_eq!(states(&report), [("one", Damaged)]);
    assert_eq!(report.outcome(), Outcome::Inconsistent);

    // A layout that only an earlier recorder wrote.
    let old = changed(&whole, |video| {
        number(video, "cam_recorder_schema_version", 3)
    });
    run.write("one.h5", &old);
    let report = run.report();
    assert_eq!(states(&report), [("one", Unsupported)]);
    assert!(reason(&report).contains('3'), "{}", reason(&report));

    // Its attributes can be read, but they contradict its images.
    let recording = changed(&whole, |video| {
        boolean(
            &video.group("recording").unwrap(),
            "capture_complete",
            false,
        );
    });
    run.write("one.h5", &recording);
    let report = run.report();
    assert_eq!(states(&report), [("one", Damaged)]);
    assert_eq!(document(&report)["artifacts"][0]["condition"], "damaged");
}

#[test]
fn a_directory_in_place_of_a_file_is_unreadable() {
    let run = stored(End::Valid);
    run.remove("one.h5");
    fs::create_dir(run.file("one.h5")).unwrap();
    let report = run.report();
    assert_eq!(states(&report), [("one", Unreadable)]);
    assert_eq!(reason(&report), "it is a directory");
}

#[cfg(unix)]
#[test]
fn links_out_of_the_run_are_not_followed() {
    let run = stored(End::Valid);
    let elsewhere = tempfile::tempdir().unwrap();
    let target = elsewhere.path().join("one.h5");
    fs::rename(run.file("one.h5"), &target).unwrap();
    std::os::unix::fs::symlink(&target, run.file("one.h5")).unwrap();
    let report = run.report();
    assert_eq!(states(&report), [("one", Unreadable)]);
    assert_eq!(reason(&report), "it is a symbolic link");

    fs::rename(run.file("runtime.jsonl"), elsewhere.path().join("log")).unwrap();
    std::os::unix::fs::symlink(elsewhere.path().join("log"), run.file("runtime.jsonl")).unwrap();
    let report = RunReport::new(run.path());
    assert_eq!(report.outcome(), Outcome::Unknown);
    assert!(report.errors()[0].contains("runtime.jsonl cannot be read: it is a symbolic link"));
}

#[test]
fn a_file_that_the_log_does_not_mention_is_an_error() {
    let run = stored(End::Valid);
    run.store("stranger", End::Valid);
    run.write("NOTES.H5", b"no recording");
    let report = run.report();
    assert_eq!(states(&report), [("one", Valid)]);
    assert_eq!(report.outcome(), Outcome::Inconsistent);
    let roles = report.recordings().iter();
    let roles: Vec<_> = roles.map(|file| (&*file.name, file.role)).collect();
    assert_eq!(
        roles,
        [
            ("NOTES.H5", FileRole::NotInLog),
            ("one.h5", FileRole::OfRequest(0)),
            ("stranger.h5", FileRole::NotInLog)
        ]
    );
}

#[test]
fn a_copy_is_an_error_and_a_second_name_is_not() {
    let run = stored(End::Valid);
    fs::copy(run.file("one.h5"), run.file("copy.h5")).unwrap();
    let report = run.report();
    assert_eq!(states(&report), [("one", Valid)]);
    assert_eq!(report.recordings()[0].role, FileRole::Extra(0));
    assert_eq!(report.outcome(), Outcome::Inconsistent);

    run.remove("copy.h5");
    fs::hard_link(run.file("one.h5"), run.file("copy.h5")).unwrap();
    let report = run.report();
    if cfg!(unix) {
        assert_eq!(report.recordings()[0].role, FileRole::SecondName(1));
        assert_eq!(report.outcome(), Outcome::Complete);
        assert_eq!(report.warnings(), ["copy.h5 is a second name of one.h5"]);
        let summary = &document(&report)["summary"];
        assert_eq!(summary["artifact_count"], 1);
        assert_eq!(summary["aliases_count"], 1);
    }
}

#[test]
fn a_file_with_the_second_name_of_a_request_belongs_to_it() {
    let run = stored(End::Valid);
    run.write("one.incomplete.h5", b"synthetic");
    let report = run.report();
    assert_eq!(states(&report), [("one", Valid)]);
    let roles = report.recordings().iter().map(|file| file.role);
    let roles: Vec<_> = roles.collect();
    assert_eq!(roles, [FileRole::OfRequest(0), FileRole::Extra(0)]);
    assert_eq!(report.outcome(), Outcome::Inconsistent);
}

/// The recorder can fail after it gave the file its final name.
#[test]
fn a_published_file_of_a_failed_request_is_not_called_valid() {
    let run = stored(End::Failed);
    run.store("one", End::Valid);
    let report = run.report();
    assert_eq!(states(&report), [("one", Unconfirmed)]);
    assert_eq!(report.outcome(), Outcome::Explained);
    assert!(!report.has_errors());
    assert!(report.warnings()[0].contains("No space left on device"));
}

#[test]
fn every_fact_that_differs_between_file_and_log_is_named() {
    type Change = fn(&rust_hdf5::H5Group);
    fn at(video: &rust_hdf5::H5Group, name: &str) -> rust_hdf5::H5Group {
        let recording = video.group("recording").unwrap();
        recording.group(name).unwrap()
    }
    let changes: [(Change, &str); 12] = [
        (
            |video| {
                let trigger = at(video, "recording_trigger");
                number(&trigger, "acknowledgement_high_started_ns", 8);
            },
            "acknowledgement_high_started_ns is 8 in the file",
        ),
        (
            |video| {
                let trigger = at(video, "recording_trigger");
                number(&trigger, "acknowledgement_high_completed_ns", 8_000_000_000);
            },
            "acknowledgement_high_completed_ns is 8000000000 in the file",
        ),
        (
            |video| {
                let trigger = at(video, "recording_trigger");
                number(&trigger, "acknowledgement_low_started_ns", 8);
            },
            "acknowledgement_low_started_ns is 8 in the file",
        ),
        (
            |video| {
                let trigger = at(video, "recording_trigger");
                number(&trigger, "acknowledgement_low_completed_ns", 8_000_000_000);
            },
            "acknowledgement_low_completed_ns is 8000000000 in the file",
        ),
        (
            |video| {
                let trigger = at(video, "recording_trigger");
                boolean(&trigger, "acknowledgement_route_startup_validated", false);
            },
            "acknowledgement_route_startup_validated is false in the file and true in the log",
        ),
        (
            |video| {
                let trigger = at(video, "recording_trigger");
                text(&trigger, "acknowledgement_route_startup_json", "{}");
            },
            "acknowledgement_route_startup_json is missing in the file",
        ),
        (
            |video| text(&at(video, "recording_trigger"), "configured_input", "F9"),
            "configured_input is F9 in the file and Ctrl+R in the log",
        ),
        (
            |video| text(&at(video, "recording_trigger"), "request_source", "manual"),
            "request_source is manual in the file and keyboard in the log",
        ),
        (
            |video| number(&at(video, "recording_trigger"), "request_detected_ns", 5),
            "request_detected_ns is 5 in the file",
        ),
        (
            |video| number(&at(video, "configuration"), "configuration_revision", 9),
            "configuration_revision is 9 in the file and 0 in the log",
        ),
        (
            |video| {
                let other = settings(3);
                text(
                    &at(video, "configuration"),
                    "resolved_configuration_json",
                    &other.json,
                );
                text(
                    &at(video, "configuration"),
                    "configuration_sha256",
                    &other.sha256,
                );
            },
            "configuration_sha256 is ",
        ),
        (
            |video| {
                number(
                    &at(video, "recording_trigger"),
                    "boundary_committed_ns",
                    6_000_000,
                )
            },
            "boundary_committed_ns is 6000000 in the file",
        ),
    ];
    for (change, expected) in changes {
        let run = stored(End::Valid);
        let content = fs::read(run.file("one.h5")).unwrap();
        run.write("one.h5", &changed(&content, change));
        let report = run.report();
        assert_eq!(
            states(&report),
            [("one", Contradictory)],
            "{}",
            reason(&report)
        );
        assert!(reason(&report).starts_with(expected), "{}", reason(&report));
        assert_eq!(report.outcome(), Outcome::Inconsistent);
    }
}

#[test]
fn a_valid_file_does_not_overrule_the_log_and_neither_the_other_way_round() {
    for (logged, found) in [(End::Valid, End::Invalid), (End::Invalid, End::Valid)] {
        let run = stored(logged);
        run.store("one", found);
        let report = run.report();
        assert_eq!(states(&report), [("one", Contradictory)]);
        assert!(reason(&report).contains("valid is "), "{}", reason(&report));
        assert_eq!(report.outcome(), Outcome::Inconsistent);
    }
}

#[test]
fn another_cause_in_the_log_than_in_the_file_is_a_contradiction() {
    let mut run = Run::start();
    run.record("one", End::Invalid);
    run.stop();
    let mut events = run.events.iter_mut();
    let complete = events.find(|one| one["event"] == "writer-complete");
    complete.unwrap()["failure_cause"] = json!("another cause");
    let report = run.report();
    assert_eq!(states(&report), [("one", Contradictory)]);
    assert!(
        reason(&report).starts_with("failure_cause is"),
        "{}",
        reason(&report)
    );
}

#[test]
fn the_sizes_of_the_files_are_told() {
    let run = stored(End::Valid);
    let size = |name| fs::metadata(run.file(name)).unwrap().len();
    let report = document(&run.report());
    assert_eq!(report["artifacts"][0]["size_bytes"], size("one.h5"));
    assert_eq!(report["summary"]["total_size_bytes"], size("one.h5"));
    assert_eq!(report["runtime"]["size_bytes"], size("runtime.jsonl"));
}

#[test]
fn settings_files_are_compared_with_the_log() {
    let mut run = Run::start();
    run.tune();
    run.stop();
    assert_eq!(run.report().outcome(), Outcome::Complete);
    let name = "effective-session-0001.toml";

    run.write(name, settings(2).toml.as_bytes());
    let report = run.report();
    let sentence = format!("{name} does not hold the settings that the log has for revision 1");
    assert_eq!(report.errors(), [sentence]);
    assert_eq!(report.outcome(), Outcome::Inconsistent);

    run.write(name, b"schema_version = ");
    let report = run.report();
    assert!(report.errors()[0].starts_with(&format!("{name} cannot be checked")));

    // The recorder saved them, but could not apply them.
    run.write(name, settings(1).toml.as_bytes());
    run.write("effective-session-0002.toml", settings(2).toml.as_bytes());
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Explained);
    assert!(report.warnings()[0].contains("effective-session-0002.toml"));
    run.remove("effective-session-0002.toml");

    run.remove(name);
    let report = run.report();
    let sentence = format!("{name} with the settings of revision 1 is missing");
    assert_eq!(report.errors(), [sentence]);
}

#[test]
fn every_other_entry_is_listed_once() {
    let run = stored(End::Valid);
    fs::create_dir(run.file("frames")).unwrap();
    run.write("notes.txt", b"synthetic");
    run.write("effective-session-0001.toml.incomplete", b"");
    let report = run.report();
    let files = report.other_files().iter();
    let files: Vec<_> = files.map(|file| (&*file.name, &file.role)).collect();
    assert_eq!(files.len(), 5);
    let unfinished = "effective-session-0001.toml.incomplete";
    assert_eq!(files[0], (unfinished, &OtherRole::UnfinishedSettings));
    assert_eq!(files[1].0, "effective-session.toml");
    assert_eq!(files[2], ("frames", &OtherRole::Foreign("a directory")));
    assert_eq!(files[3], ("notes.txt", &OtherRole::Foreign("a file")));
    assert_eq!(files[4], ("runtime.jsonl", &OtherRole::Log));
}

#[test]
fn hostile_names_and_texts_do_not_reach_the_terminal() {
    let mut run = Run::start();
    run.accept("one");
    run.about(
        "one",
        "writer-failure",
        json!({"error": "\u{1b}[2J\nOutcome: complete"}),
    );
    run.count("publication_failures");
    run.stop();
    if cfg!(unix) {
        run.write("a\u{1b}[31m\nb.h5", b"");
    }
    let report = run.report();
    let text = report.text();
    assert!(!text.contains('\u{1b}'));
    assert!(
        !text
            .lines()
            .any(|line| line.trim_start().starts_with("Outcome: complete"))
    );
    let json = report.json(&BTreeMap::<String, u8>::new());
    assert!(
        json.bytes()
            .all(|byte| byte == b'\n' || (b' '..=b'~').contains(&byte))
    );
}

#[test]
fn a_report_changes_nothing_in_the_directory() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.record("two", End::Incomplete);
    run.write("runtime.jsonl", run.log().as_bytes());
    let state = || {
        let entries = fs::read_dir(run.path()).unwrap().map(Result::unwrap);
        let entries = entries.map(|entry| {
            let modified = entry.metadata().unwrap().modified().unwrap();
            (
                entry.file_name(),
                (modified, fs::read(entry.path()).unwrap()),
            )
        });
        entries.collect::<BTreeMap<_, _>>()
    };
    let before = state();
    let permissions = |readonly| {
        for entry in fs::read_dir(run.path()).unwrap().map(Result::unwrap) {
            let mut permissions = entry.metadata().unwrap().permissions();
            #[allow(
                clippy::permissions_set_readonly_false,
                reason = "it was not set before"
            )]
            permissions.set_readonly(readonly);
            fs::set_permissions(entry.path(), permissions).unwrap();
        }
    };
    permissions(true);
    let report = RunReport::new(run.path());
    assert_eq!(states(&report), [("one", Valid), ("two", Incomplete)]);
    assert!(before == state());
    permissions(false);
}

#[test]
fn unreadable_facts_of_one_file_do_not_stop_the_report() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.record("two", End::Valid);
    run.stop();
    run.write("one.h5", b"");
    let report = run.report();
    assert_eq!(states(&report), [("one", Damaged), ("two", Valid)]);
    assert!(matches!(
        report.recordings()[0].condition,
        Condition::Damaged(_)
    ));
}

/// An unfinished file can be the only copy of the images, a directory cannot.
#[test]
fn an_obstacle_at_the_unfinished_name_is_no_rest_of_a_recording() {
    let rest = stored(End::Failed);
    rest.write("one.incomplete.h5", b"half of a file");
    let report = rest.report();
    assert!(!report.has_errors(), "{:?}", report.errors());

    let obstacles: [fn(&Path); 2] = [
        |path| fs::create_dir(path).unwrap(),
        #[cfg(unix)]
        |path| std::os::unix::fs::symlink("nowhere", path).unwrap(),
        #[cfg(not(unix))]
        |path| fs::create_dir(path).unwrap(),
    ];
    for put in obstacles {
        let run = stored(End::Failed);
        put(&run.file("one.incomplete.h5"));
        let report = run.report();
        assert_eq!(states(&report), [("one", Failed)]);
        assert_eq!(report.requests()[0].file, None);
        let is_told = |start: &str| report.errors().iter().any(|one| one.starts_with(start));
        assert!(is_told(
            "one.h5: failed - No space left on device; nothing of it is left"
        ));
        assert!(
            is_told("one.incomplete.h5: it is a"),
            "{:?}",
            report.errors()
        );
    }
}

/// Whoever sees the finished name takes the recording for a whole one.
#[cfg(unix)]
#[test]
fn an_incomplete_recording_must_not_have_a_finished_name_as_well() {
    let run = stored(End::Incomplete);
    fs::hard_link(run.file("one.incomplete.h5"), run.file("one.h5")).unwrap();
    let report = run.report();
    assert_eq!(states(&report), [("one", Incomplete)]);
    assert_eq!(report.outcome(), Outcome::Inconsistent);
    assert_eq!(
        report.errors(),
        [
            "one.h5 is the name of a finished recording, but it is a second name of \
          one.incomplete.h5, which is incomplete"
        ]
    );
    // This one says what it is.
    run.rename("one.h5", "copy.incomplete.h5");
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Explained);
    assert!(!report.has_errors());
}

/// The writer keeps the whole text in the log and only its beginning in the file.
#[test]
fn a_cause_can_be_shortened_as_the_writer_does_it() {
    let cause = "z".repeat(3000);
    for (stored, state) in [
        (cause.clone(), Incomplete),
        (format!("{} [cut]", &cause[..494]), Incomplete),
        (format!("{} [cut]", &cause[..493]), Contradictory),
        (format!("{} [cut]", &cause[..495]), Contradictory),
        (cause[..500].to_owned(), Contradictory),
        (format!("y{} [cut]", &cause[..493]), Contradictory),
        ("z [cut]".into(), Contradictory),
    ] {
        let mut run = stored_as(&stored);
        let mut events = run.events.iter_mut();
        let incomplete = events.find(|one| one["event"] == "segment-incomplete");
        incomplete.unwrap()["failure_cause"] = json!(cause);
        let report = run.report();
        assert_eq!(states(&report), [("one", state)], "{}", stored.len());
        assert_eq!(report.has_errors(), state != Incomplete);
    }
}

fn stored_as(cause: &str) -> Run {
    let mut run = Run::start();
    run.record("one", End::Incomplete);
    run.stop();
    let name = "one.incomplete.h5";
    let content = fs::read(run.file(name)).unwrap();
    let change = |video: &rust_hdf5::H5Group| {
        text(&video.group("recording").unwrap(), "failure_cause", cause);
    };
    run.write(name, &changed(&content, change));
    run
}

/// The file shows that its name is wrong, whatever the log lacks.
#[test]
fn an_incomplete_recording_with_a_finished_name_is_an_error_without_its_request() {
    let run = Run::start();
    run.store("one", End::Incomplete);
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Unknown);
    assert!(!report.has_errors(), "{:?}", report.errors());
    run.rename("one.incomplete.h5", "one.h5");
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Unknown);
    assert!(report.has_errors());
}
