//! Logs that are cut off, damaged, contradictory or of another version.

use crate::run::*;
use cam_recorder_events::{SessionEnd, UnknownEnd};
use cam_recorder_run_report::{Outcome, RequestState::*, RunReport};
use serde_json::json;
use std::{fs, io::Write};

fn run() -> Run {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.record("two", End::Invalid);
    run
}

fn unknown(report: &RunReport) -> UnknownEnd {
    match report.session_end() {
        SessionEnd::Unknown(reason) => reason,
        SessionEnd::Stopped(_) => panic!("the end is known"),
    }
}

/// An acceptance case of the report: such a log never gives a clean outcome.
#[test]
fn a_log_that_is_cut_anywhere_never_has_a_known_outcome() {
    let mut run = run();
    run.stop();
    let log = run.log();
    assert_eq!(run.report().outcome(), Outcome::Explained);
    let last_line = log.trim_end().rfind('\n').unwrap() + 1;
    let cuts = (0..log.len()).step_by(97).chain(last_line - 1..log.len());
    for cut in cuts {
        run.write("runtime.jsonl", &log.as_bytes()[..cut]);
        let report = RunReport::new(run.path());
        assert_eq!(report.outcome(), Outcome::Unknown, "after {cut} bytes");
        // A recorder that is still running can be in the middle of a line.
        assert!(!report.has_errors(), "after {cut} bytes");
        let has = |part| report.warnings().iter().any(|one| one.contains(part));
        assert!(has("The log has no end"), "after {cut} bytes");
        if cut > 0 && log.as_bytes()[cut - 1] != b'\n' {
            assert_eq!(unknown(&report), UnknownEnd::Truncated);
            assert!(has("truncated"), "after {cut} bytes");
        }
    }
}

#[test]
fn a_killed_recorder_leaves_an_unknown_outcome_without_an_error() {
    let mut run = run();
    run.accept("three");
    run.capture("three", End::Valid);
    run.store("three", End::Incomplete);
    run.accept("four");
    run.capture("four", End::Valid);
    run.store("four", End::Valid);
    run.accept("five");
    let report = run.report();
    assert_eq!(
        states(&report),
        [
            ("one", Valid),
            ("two", Invalid),
            ("three", Unfinished),
            ("four", Unconfirmed),
            ("five", Pending)
        ]
    );
    assert_eq!(report.outcome(), Outcome::Unknown);
    assert_eq!(unknown(&report), UnknownEnd::NoShutdown);
    assert!(!report.has_errors(), "{:?}", report.errors());
    assert!(
        report
            .text()
            .contains("the log ends before the session does")
    );
}

/// The log was read before the files, so the last ones can be from later on.
#[test]
fn a_recorder_that_is_still_writing_is_no_error() {
    let mut run = run();
    run.accept("three");
    run.write("three.incomplete.h5", b"half of a file");
    run.write("four.incomplete.h5", b"half of a file");
    let report = run.report();
    assert_eq!(states(&report)[2], ("three", Unfinished));
    assert_eq!(report.outcome(), Outcome::Unknown);
    assert!(!report.has_errors(), "{:?}", report.errors());

    // At the end of the session nobody writes any more.
    run.count("publication_failures");
    run.stop();
    let report = run.report();
    assert_eq!(states(&report)[2], ("three", Unfinished));
    assert_eq!(report.outcome(), Outcome::Inconsistent);
    let errors = report.errors();
    let has = |start| errors.iter().any(|error| error.starts_with(start));
    assert!(has("three.h5: unfinished - "), "{errors:?}");
    assert!(has("four.incomplete.h5: "), "{errors:?}");
}

/// Without a clean stop nobody switched the outputs off.
#[test]
fn a_log_without_an_end_tells_what_can_still_be_on() {
    let text = run().report().text();
    let outcome =
        "Outcome: unknown - the recorder is still running or was ended without a clean stop\n";
    assert!(text.contains(outcome), "{text}");
    let warning = "Warning: The log has no end. Either the recorder is still running, or it was \
                   ended without a clean stop. Then the acknowledgement output and the Frame Triggers \
                   may still be on\n";
    assert!(text.contains(warning), "{text}");
    let mut run = run();
    run.stop();
    let text = run.report().text();
    assert!(!text.contains("clean stop"), "{text}");
}

/// What can still be used is the first question after a crash.
#[test]
fn a_valid_recording_is_only_valid_up_to_the_end_of_a_cut_log() {
    let sentence = "\n  Valid recordings: they have no known fault up to the end of the log. A \
                    fault that was not logged any more would be missing here\n";
    let mut run = Run::start();
    run.record("two", End::Invalid);
    let is_final = |report: &RunReport| document(report)["summary"]["request_states_final"].clone();
    let report = run.report();
    assert!(!report.text().contains("Valid recordings"));
    assert_eq!(is_final(&report), json!(false));
    run.record("one", End::Valid);
    let report = run.report();
    assert!(report.text().contains(sentence), "{}", report.text());
    assert_eq!(is_final(&report), json!(false));
    run.stop();
    let report = run.report();
    assert!(!report.text().contains("Valid recordings"));
    assert_eq!(is_final(&report), json!(true));
}

/// A log can have its end and still not show everything before it.
#[test]
fn an_end_alone_does_not_make_a_log_whole() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.stop();
    let is_final = |report: &RunReport| document(report)["summary"]["request_states_final"].clone();
    assert_eq!(is_final(&run.report()), json!(true));

    // Another count than the events give.
    let end = run.events.last_mut().unwrap();
    end["summary"]["rejected"] = json!(1);
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Unknown);
    // It is not known which of the two is wrong, or what else is.
    assert_eq!(states(&report), [("one", Doubtful)]);
    assert_eq!(is_final(&report), json!(false));
    run.events.last_mut().unwrap()["summary"]["rejected"] = json!(0);

    // Nothing in it is wrong, but it goes on.
    let last = run.events.last().unwrap().clone();
    run.event("shutdown-requested", json!({"reason": "ctrl-c"}));
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Unknown);
    assert_eq!(states(&report), [("one", Valid)]);
    assert_eq!(is_final(&report), json!(false));
    assert!(report.text().contains("\n  Valid recordings: "));
    run.events.pop();
    assert_eq!(run.events.last(), Some(&last));

    let log = run.log();
    let (first, others) = log.split_once('\n').unwrap();
    let damaged = format!("{first}\nsynthetic\n{others}");
    run.write("runtime.jsonl", damaged.as_bytes());
    let report = RunReport::new(run.path());
    assert_eq!(report.outcome(), Outcome::Unknown);
    assert_eq!(states(&report), [("one", Doubtful)]);
    assert_eq!(is_final(&report), json!(false));
    assert!(!report.text().contains("Valid recordings: "));
}

/// The recorder has ended for certain here.
#[test]
fn a_damaged_line_does_not_mean_that_the_recorder_is_running() {
    let mut run = run();
    run.accept("three");
    run.stop();
    run.write(
        "runtime.jsonl",
        ("synthetic\n".to_owned() + &run.log()).as_bytes(),
    );
    let report = RunReport::new(run.path());
    assert_eq!(states(&report)[2], ("three", Missing));
    let text = report.text();
    let outcome = "Outcome: unknown - log and files do not show everything that happened\n";
    assert!(text.contains(outcome), "{text}");
    assert!(!text.contains("The log has no end"), "{text}");
}

/// A line after the end of the session is no sign of a running recorder.
#[test]
fn a_cut_line_after_the_end_of_the_session_is_an_error() {
    let mut run = run();
    run.stop();
    let log = run.log() + "{\"event\":\"lifecy";
    run.write("runtime.jsonl", log.as_bytes());
    let report = RunReport::new(run.path());
    assert_eq!(report.outcome(), Outcome::Unknown);
    assert!(report.has_errors());
    assert!(!report.text().contains("The log has no end"));
}

/// Only unfinished files are still written.
#[test]
fn a_damaged_file_with_a_finished_name_is_an_error_at_any_time() {
    let run = run();
    run.write("three.h5", b"half of a file");
    let report = run.report();
    assert!(report.errors()[0].starts_with("three.h5: "));
}

/// The end of a line that a killed recorder did not write is no fault.
#[test]
fn a_last_line_without_its_end_raises_no_doubt_about_recordings() {
    let run = run();
    let mut log = run.log();
    log.push_str("{\"event\":\"lifecy");
    run.write("runtime.jsonl", log.as_bytes());
    let report = RunReport::new(run.path());
    assert_eq!(states(&report)[0], ("one", Valid));
    assert_eq!(report.outcome(), Outcome::Unknown);
}

/// Nobody knows which files a directory has that cannot be listed.
#[cfg(unix)]
#[test]
fn a_directory_without_a_listing_did_not_change() {
    use std::os::unix::fs::PermissionsExt;
    let mut run = run();
    run.stop();
    run.write("runtime.jsonl", run.log().as_bytes());
    let permit = |mode| fs::set_permissions(run.path(), fs::Permissions::from_mode(mode)).unwrap();
    permit(0o311);
    let report = RunReport::new(run.path());
    // Permissions do not hold for everybody.
    let is_refused = fs::read_dir(run.path()).is_err();
    permit(0o755);
    if is_refused {
        assert_eq!(states(&report), [("one", Missing), ("two", Missing)]);
        let reason = report.requests()[0].reason.as_deref().unwrap();
        assert!(reason.starts_with("not all files of the directory are known"));
        let document = document(&report);
        assert_eq!(document["changed_during_inspection"], false);
        assert_eq!(document["summary"]["stored_frame_count_complete"], false);
        assert_eq!(report.outcome(), Outcome::Unknown);
    }
}

#[test]
fn a_damaged_line_is_named_and_does_not_hide_the_others() {
    let mut run = run();
    run.stop();
    let log = run.log();
    let acceptance = 1 + log
        .lines()
        .position(|line| line.contains("accepted\""))
        .unwrap();
    let damaged = log.replacen("\"decision\":\"accepted\"", "\"decision\":accepted", 1);
    assert_ne!(damaged, log);
    run.write("runtime.jsonl", damaged.as_bytes());
    let report = RunReport::new(run.path());
    assert_eq!(states(&report), [("one", Unconfirmed), ("two", Invalid)]);
    assert_eq!(report.outcome(), Outcome::Unknown);
    let sentence = format!("Line {acceptance} of the log cannot be read: ");
    assert!(
        report.errors()[0].starts_with(&sentence),
        "{:?}",
        report.errors()
    );
}

#[test]
fn logs_of_other_versions_are_refused_with_their_version() {
    for (version, shown) in [(json!(1), "1"), (json!(3), "3"), (json!("2"), "\"2\"")] {
        let mut run = run();
        run.stop();
        for event in &mut run.events {
            event["event_version"] = version.clone();
        }
        run.events[0]
            .as_object_mut()
            .unwrap()
            .remove("event_version");
        let report = run.report();
        assert_eq!(report.outcome(), Outcome::Unknown);
        let sentence = format!(
            "runtime.jsonl is not supported: its event_version is {shown}, this version reads 2"
        );
        // One sentence for the log, not one for each line, also if the first one
        // has no version.
        assert_eq!(report.errors(), [sentence]);
        assert!(report.requests().is_empty());
        assert_eq!(
            document(&report)["runtime"]["unsupported_event_version"],
            shown
        );
    }
}

#[test]
fn a_log_with_lines_of_two_versions_is_not_refused_as_a_whole() {
    let mut run = run();
    run.stop();
    for (event, version) in run.events.iter_mut().zip([1, 3]) {
        event["event_version"] = json!(version);
    }
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Unknown);
    // The settings were in one of the lines.
    assert_eq!(states(&report)[1], ("two", Unconfirmed));
    let errors = report.errors();
    eprintln!("{errors:#?}");
    assert!(errors[0].starts_with("Line 1 of the log cannot be read: unsupported"));
    assert!(errors[1].starts_with("1 more lines"), "{errors:?}");
}

#[test]
fn a_log_that_contradicts_itself_proves_no_recording() {
    let mut run = Run::start();
    run.accept("one");
    run.finish("one", End::Valid);
    // The recording was called valid before.
    run.about(
        "one",
        "segment-incomplete",
        json!({"path": id("one").replace(".h5", ".incomplete.h5"), "failure_cause": "stopped",
            "frame_counts": {}, "camera_timing": {}}),
    );
    run.accept("two");
    run.accept("two");
    run.finish("two", End::Valid);
    run.stop();
    let report = run.report();
    assert_eq!(
        states(&report),
        [("one", Contradictory), ("two", Contradictory)]
    );
    assert_eq!(report.outcome(), Outcome::Unknown);
    let reason = report.requests()[1].reason.as_deref().unwrap();
    assert!(reason.contains("accepts a recording that was already accepted"));
}

#[test]
fn a_result_with_another_path_is_none() {
    let mut run = run();
    let results = run.events.iter_mut();
    let mut results = results.filter(|event| event["event"] == "writer-complete");
    results.next().unwrap()["path"] = json!(id("other"));
    run.stop();
    let report = run.report();
    assert_eq!(states(&report), [("one", Contradictory), ("two", Invalid)]);
    let request = &document(&report)["requests"][0];
    assert_eq!(request["logged_result"], json!(null));
    let reason = request["reason"].as_str().unwrap();
    assert!(reason.contains("has a path that does not fit"), "{reason}");
}

#[test]
fn a_summary_with_other_counts_is_an_error() {
    let mut run = run();
    run.count("saved_valid");
    run.stop();
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Unknown);
    assert!(
        report.errors()[0].contains("counts 2"),
        "{:?}",
        report.errors()
    );
}

#[test]
fn a_directory_without_a_log_proves_nothing() {
    let run = run();
    let report = RunReport::new(run.path());
    assert_eq!(report.outcome(), Outcome::Unknown);
    assert!(!report.has_errors(), "{:?}", report.errors());
    assert!(report.requests().is_empty());
    let roles = report.recordings().iter().map(|file| file.role.as_str());
    assert_eq!(roles.collect::<Vec<_>>(), ["unexplained", "unexplained"]);
    assert_eq!(document(&report)["runtime"]["available"], false);
    let advice = "This is not the directory of a session, or its log was removed. Give the \
                  directory that has runtime.jsonl";
    assert!(report.text().contains(advice), "{}", report.text());
}

#[test]
fn a_directory_that_does_not_exist_is_an_error() {
    let report = RunReport::new(&tempfile::tempdir().unwrap().path().join("none"));
    assert_eq!(report.outcome(), Outcome::Unknown);
    assert!(report.errors()[0].starts_with("The directory cannot be read"));
}

#[test]
fn events_of_a_later_version_keep_a_run_from_being_complete() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.event("lens-changed", json!({"camera_id": "SYN-A"}));
    run.stop();
    let report = run.report();
    assert_eq!(states(&report), [("one", Valid)]);
    assert_eq!(report.outcome(), Outcome::Explained);
    assert_eq!(
        document(&report)["runtime"]["unknown_events"]["lens-changed"],
        1
    );
}

/// The log is read as a stream, so that its length does not matter.
#[test]
fn a_log_of_more_than_64_mib_is_read_to_its_end() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    let before = run.log();
    run.events.clear();
    run.event(
        "preview-failure",
        json!({"message": "x".repeat(900_000), "phase": "display"}),
    );
    let long = run.log();
    run.events.clear();
    run.record("two", End::Invalid);
    run.stop();
    let mut file = fs::File::create(run.file("runtime.jsonl")).unwrap();
    file.write_all(before.as_bytes()).unwrap();
    for _ in 0..80 {
        file.write_all(long.as_bytes()).unwrap();
    }
    file.write_all(run.log().as_bytes()).unwrap();
    assert!(file.metadata().unwrap().len() > 64 * 1024 * 1024);
    let report = RunReport::new(run.path());
    assert_eq!(states(&report), [("one", Valid), ("two", Invalid)]);
    assert_eq!(
        report.outcome(),
        Outcome::Explained,
        "{:?}",
        report.errors()
    );
    assert_eq!(
        document(&report)["runtime"]["event_counts"]["preview-failure"],
        80
    );
    // Of each long text only the beginning is kept.
    assert!(report.text().len() < 400_000);
}

/// The log contradicts itself, but it still tells of the acceptance.
#[test]
fn an_acceptance_counts_although_another_event_comes_first() {
    let mut run = Run::start();
    run.record("one", End::Valid);
    run.stop();
    let accepted = run.events.iter().position(|one| one["event"] == "request");
    let accepted = accepted.unwrap();
    run.events.swap(accepted, accepted + 1);
    let report = run.report();
    assert_eq!(report.outcome(), Outcome::Unknown);
    assert_eq!(states(&report), [("one", Contradictory)]);
    let document = document(&report);
    assert_eq!(document["summary"]["accepted_count"], json!(1));
    assert_eq!(document["requests"][0]["accepted"], json!(true));
    assert_eq!(document["requests"][0]["source"], json!("keyboard"));
}

/// The end of a log that was cut off hides nothing of what comes before.
#[test]
fn a_cut_line_does_not_hide_earlier_damage() {
    let mut run = Run::start();
    run.events.insert(1, run.events[0].clone());
    run.accept("one");
    run.write("runtime.jsonl", (run.log() + "{").as_bytes());
    let report = RunReport::new(run.path());
    assert!(report.has_errors());
    assert_eq!(unknown(&report), UnknownEnd::SeveralStarts);
    assert_eq!(states(&report), [("one", Missing)]);

    let mut run = Run::start();
    run.accept("one");
    run.write("runtime.jsonl", (run.log() + "{").as_bytes());
    let report = RunReport::new(run.path());
    assert!(!report.has_errors());
    assert_eq!(states(&report), [("one", Pending)]);
}
