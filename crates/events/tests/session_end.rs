//! When the log of a session proves how it ended.

mod common;

use cam_recorder_events::{
    Conflict, Decoded, LogReader, ReadLimits, RecordingResult, RecordingSummary, SessionEnd,
    UnknownEnd,
};
use common::{Recorder, SESSION, text};
use proptest::prelude::*;
use serde_json::{Value, json};

fn end_of(log: impl AsRef<[u8]>) -> SessionEnd {
    let mut reader = LogReader::new(log.as_ref());
    reader.by_ref().for_each(drop);
    reader.session_end()
}

fn end_of_events(events: &[Value]) -> SessionEnd {
    end_of(text(events))
}

/// The lines of the example session.
fn example() -> Vec<Value> {
    let lines = SESSION.lines();
    lines
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn contradiction(line: usize, conflict: Conflict) -> SessionEnd {
    let line = line as u64;
    SessionEnd::Unknown(UnknownEnd::Contradiction { line, conflict })
}

fn count(what: &'static str, summary: u64, events: u64) -> Conflict {
    Conflict::Count {
        what,
        summary,
        events,
    }
}

#[test]
fn different_run_directories_cannot_form_one_session() {
    let log = SESSION.replacen("/data/record-2030", "/data/record-2031", 1);
    // The first line that names the directory again.
    assert_eq!(end_of(&log), contradiction(4, Conflict::RunDirectory));
    let SessionEnd::Unknown(reason) = end_of(log) else {
        unreachable!()
    };
    assert_eq!(
        reason.to_string(),
        "line 4 of the log belongs to another run directory than the lines before it"
    );
}

#[test]
fn shutdown_cannot_erase_recorded_rejections() {
    let log = SESSION.replacen(r#""rejected":2"#, r#""rejected":0"#, 1);
    let SessionEnd::Unknown(reason) = end_of(log) else {
        panic!("two requests were rejected")
    };
    let line = line_of("shutdown-complete/0") + 1;
    assert_eq!(
        reason.to_string(),
        format!(
            "line {line} of the log counts 0 rejected requests, but the lines before it have 2"
        )
    );
}

#[test]
fn shutdown_cannot_turn_the_results_of_recordings_into_others() {
    let shutdown = example().len();
    let summary = |valid, invalid, incomplete, failures| {
        let mut events = example();
        events[shutdown - 1]["summary"] = json!({"accepted": 4, "saved_valid": valid,
            "saved_invalid": invalid, "incomplete": incomplete,
            "publication_failures": failures, "rejected": 2});
        end_of_events(&events)
    };
    assert!(matches!(summary(1, 1, 1, 1), SessionEnd::Stopped(_)));
    for (summary, conflict) in [
        (summary(4, 0, 0, 0), count("valid recording", 4, 1)),
        (summary(1, 2, 0, 1), count("invalid recording", 2, 1)),
        (summary(1, 1, 0, 2), count("incomplete recording", 0, 1)),
    ] {
        assert_eq!(summary, contradiction(shutdown, conflict));
    }
    let mut events = example();
    events[shutdown - 1]["summary"] = json!({"accepted": 3, "saved_valid": 1,
        "saved_invalid": 1, "incomplete": 1, "publication_failures": 0, "rejected": 2});
    let conflict = count("publication failure", 0, 1);
    assert_eq!(end_of_events(&events), contradiction(shutdown, conflict));
}

/// The line of an event, counted from 0, from its name and how many of that
/// name come before it, such as `request/0`.
fn line_of(place: &str) -> usize {
    let (name, before) = place.split_once('/').unwrap();
    let lines = example().into_iter().enumerate();
    let mut named = lines.filter(|(_, event)| event["event"] == name);
    named.nth(before.parse().unwrap()).unwrap().0
}

/// The example session after one fact of one event has changed.
fn changed(place: &str, key: &str, value: Value) -> Vec<Value> {
    let mut events = example();
    let fact = &mut events[line_of(place)][key];
    assert!(!fact.is_null() && *fact != value, "{place} {key}");
    *fact = value;
    events
}

#[test]
fn an_event_that_contradicts_an_earlier_one_makes_the_outcome_unknown() {
    let other_run = json!("/data/record-20310102T030405.000006Z/clip-000001.h5");
    let other_file = json!("/data/record-20300102T030405.000006Z/clip-000009.h5");
    let check = |conflict, value: &Value, facts: &[(&str, &str)]| {
        for (place, key) in facts {
            let end = end_of_events(&changed(place, key, value.clone()));
            let expected = contradiction(line_of(place) + 1, conflict);
            assert_eq!(end, expected, "{place} {key}");
        }
    };
    let run_directory = [
        ("startup/0", "run_directory"),
        ("startup/1", "run_directory"),
        ("preview-ready/0", "run_directory"),
    ];
    check(Conflict::RunDirectory, &json!("/x"), &run_directory);
    let files_of_the_run = [
        ("startup/0", "effective_configuration_path"),
        ("configuration-applied/0", "snapshot"),
        ("request/0", "event_id"),
    ];
    check(Conflict::RunDirectory, &other_run, &files_of_the_run);
    let configuration = [("startup/0", "configuration_path")];
    check(Conflict::ConfigurationPath, &json!("/x"), &configuration);
    check(Conflict::RunId, &json!("0b"), &[("startup/1", "run_id")]);

    let first_acquisition = [
        ("session-start/0", "acquisition_index"),
        ("lifecycle/0", "acquisition_index"),
        ("request/0", "capture_acquisition_index"),
    ];
    check(Conflict::Acquisition, &json!(2), &first_acquisition);
    let second_acquisition = [
        ("startup/1", "acquisition_index"),
        ("shutdown-complete/0", "acquisition_index"),
    ];
    check(Conflict::Acquisition, &json!(1), &second_acquisition);
    let next_acquisition = [("recovery-restarting/0", "next_acquisition_index")];
    check(Conflict::Acquisition, &json!(3), &next_acquisition);
    check(Conflict::Acquisition, &json!(u64::MAX), &next_acquisition);

    let time = [("lifecycle/1", "monotonic_ns")];
    check(Conflict::OlderThanStart, &json!(999), &time);
    let last_revision = [("shutdown-complete/0", "configuration_revision")];
    check(Conflict::Revision, &json!(0), &last_revision);
    let first_revision = [
        ("request/0", "configuration_revision"),
        ("lifecycle/0", "configuration_revision"),
        ("startup/0", "configuration_revision"),
    ];
    check(Conflict::Revision, &json!(1), &first_revision);

    let recordings = [
        ("capture-complete/0", "event_id"),
        ("writer-complete/1", "event_id"),
        ("writer-failure/0", "event_id"),
    ];
    check(Conflict::NeverAccepted, &other_file, &recordings);
    let acceptance = [
        ("capacity-released/0", "configuration_revision"),
        ("writer-failure/0", "capture_acquisition_index"),
    ];
    for (place, key) in acceptance {
        let value = json!(if key == "configuration_revision" {
            1
        } else {
            3
        });
        check(Conflict::Acceptance, &value, &[(place, key)]);
    }
    let paths = [("writer-start/0", "path"), ("writer-complete/0", "path")];
    check(Conflict::RecordingPath, &other_file, &paths);
    let incomplete = [
        ("segment-incomplete-queued/0", "path"),
        ("segment-incomplete/0", "path"),
    ];
    check(Conflict::RecordingPath, &other_run, &incomplete);
}

#[test]
fn a_wrong_fact_is_noticed_by_a_later_event_that_repeats_it() {
    let other_file = json!("/data/record-20300102T030405.000006Z/clip-000009.h5");
    let check = |place, key, value, noticed_by, conflict| {
        let end = end_of_events(&changed(place, key, value));
        let expected = contradiction(line_of(noticed_by) + 1, conflict);
        assert_eq!(end, expected, "{place} {key}");
    };
    let (request, next) = ("request/0", "acknowledgement/0");
    check(
        request,
        "event_id",
        other_file,
        next,
        Conflict::NeverAccepted,
    );

    // The verdict on the capture is in `frame-loss`.
    let written = "writer-complete/0";
    check(
        "frame-loss/0",
        "valid",
        json!(false),
        written,
        Conflict::Verdict,
    );
}

/// Also if the summary agrees with the later event.
#[test]
fn a_stored_recording_cannot_get_another_verdict_or_result() {
    let last = line_of("shutdown-complete/0");
    let stored = &example()[line_of("writer-complete/0")];
    let end_with = |place: &str, counted_as: &str| {
        let mut events = example();
        let mut later = events[line_of(place)].clone();
        for key in [
            "event_id",
            "capture_acquisition_index",
            "configuration_revision",
        ] {
            later[key] = stored[key].clone();
        }
        later["acquisition_index"] = events[last]["acquisition_index"].clone();
        match place {
            "frame-loss/0" => later["valid"] = json!(false),
            "writer-start/0" => later["path"] = stored["path"].clone(),
            "segment-incomplete/0" | "segment-incomplete-queued/0" => {
                let path = stored["path"].as_str().unwrap();
                later["path"] = path.replace(".h5", ".incomplete.h5").into();
            }
            _ => {}
        }
        let summary = &mut events[last]["summary"];
        for (key, more) in [("saved_valid", -1), (counted_as, 1)] {
            summary[key] = (summary[key].as_i64().unwrap() + more).into();
        }
        events.insert(last, later);
        end_of_events(&events)
    };
    for (place, counted_as, conflict) in [
        ("frame-loss/0", "saved_invalid", Conflict::Place),
        ("segment-incomplete/0", "incomplete", Conflict::Place),
        ("writer-failure/0", "publication_failures", Conflict::Place),
        (
            "segment-incomplete-queued/0",
            "saved_invalid",
            Conflict::Verdict,
        ),
        ("writer-start/0", "saved_invalid", Conflict::Place),
    ] {
        let end = end_with(place, counted_as);
        assert_eq!(end, contradiction(last + 1, conflict), "{place}");
    }
}

/// The last event of each session needs one that is missing.
#[test]
fn an_event_without_its_cause_is_a_contradiction() {
    let sessions: [fn(&mut Recorder); 10] = [
        |recorder| {
            // No request without cameras.
            recorder.accept();
            recorder.events.pop();
        },
        |recorder| {
            recorder.open();
            recorder.close(false);
            recorder.accept();
            recorder.events.pop();
        },
        |recorder| {
            recorder.open();
            recorder.emit("startup", recorder.last("startup"));
        },
        |recorder| {
            // Something still works after the cameras have stopped.
            recorder.open();
            recorder.fail();
            recorder.emit("camera-timing", json!({}));
        },
        |recorder| {
            recorder.open();
            recorder.emit("recovery-started", json!({}));
        },
        |recorder| {
            recorder.open();
            recorder.emit("recovery-cancelled", json!({}));
        },
        |recorder| {
            recorder.open();
            recorder.fail();
            recorder.restart();
            recorder.emit("recovery-complete", json!({}));
        },
        |recorder| {
            recorder.open();
            let recording = recorder.accept();
            recorder.start_writing(recording, "incomplete");
            recorder.finish(None);
            // The acknowledgement can still be on.
            recorder.events.pop();
        },
        |recorder| {
            recorder.open();
            recorder.accept();
            // It is not valid, but it is whole.
            recorder.capture(false);
            recorder.events.pop();
            recorder.finish(None);
            recorder.events.pop();
        },
        |recorder| {
            recorder.open();
            recorder.accept();
            recorder.capture(true);
            // Nothing says whether frames were lost.
            recorder
                .events
                .retain(|event| event["event"] != "frame-loss");
            recorder.finish(None);
            recorder.events.pop();
        },
    ];
    for session in sessions {
        let mut recorder = Recorder::new();
        session(&mut recorder);
        let events = recorder.events;
        let last = events.last().unwrap();
        let expected = contradiction(events.len(), Conflict::Place);
        assert_eq!(end_of_events(&events), expected, "{last}");
    }
}

/// The proof of its frames would mean that it is whole.
#[test]
fn an_unfinished_recording_has_no_summary() {
    for valid in [true, false] {
        let mut recorder = Recorder::new();
        recorder.open();
        recorder.accept();
        recorder.capture(valid);
        recorder.finish(Some("incomplete"));
        let place = recorder.place("segment-incomplete");
        let expected = contradiction(place + 1, Conflict::Verdict);
        assert_eq!(end_of_events(&recorder.stop().events), expected);
    }
}

#[test]
fn a_whole_capture_does_not_end_unfinished() {
    for has_fault in [false, true] {
        let mut recorder = Recorder::new();
        recorder.open();
        let recording = recorder.accept();
        recorder.deliver();
        if has_fault {
            recorder.emit_for(&recording, "integrity-fault", json!({}));
        }
        recorder.start_writing(recording, "incomplete");
        recorder.finish(None);
        let place = recorder.place("segment-incomplete");
        let expected = contradiction(place + 1, Conflict::Place);
        assert_eq!(end_of_events(&recorder.stop().events), expected);
    }
}

#[test]
fn nothing_is_queued_after_a_result() {
    let mut recorder = Recorder::new();
    recorder.open();
    let recording = recorder.accept();
    recorder.capture(false);
    recorder.finish(None);
    let place = recorder.events.len();
    let path = recording.path.replace(".h5", ".incomplete.h5");
    let facts = json!({"path": path});
    recorder.emit_for(&recording, "segment-incomplete-queued", facts);
    let expected = contradiction(place + 1, Conflict::Place);
    assert_eq!(end_of_events(&recorder.stop().events), expected);
}

/// Only the operator changes them, and that has an event of its own.
#[test]
fn a_recovery_goes_on_with_the_same_settings() {
    let mut recorder = Recorder::new();
    recorder.open();
    recorder.recover();
    let place = recorder.place("startup");
    let events = recorder.stop().events;
    assert!(matches!(end_of_events(&events), SessionEnd::Stopped(_)));
    let expected = contradiction(place + 1, Conflict::Settings);

    let mut other_window = events.clone();
    let startup = &mut other_window[place];
    startup["pre_trigger_frames"] = json!(60);
    startup["post_trigger_frames"] = json!(140);
    let window = json!({"pre_trigger_frames": 60, "post_trigger_frames": 140});
    startup["resolved_configuration"]["recording"] = window;
    assert_eq!(end_of_events(&other_window), expected);

    let mut other_camera = events;
    let startup = &mut other_camera[place];
    startup["resolved_configuration"]["camera2"]["hardware_id"] = json!("SYN-TOP");
    assert_eq!(end_of_events(&other_camera), expected);
}

/// Its line can come before the `startup` that has the settings.
#[test]
fn the_hardware_has_the_cameras_of_the_settings() {
    for is_early in [false, true] {
        let mut recorder = Recorder::new();
        recorder.open();
        if is_early {
            recorder.move_before("hardware-configuration", "startup");
        }
        let place = recorder.place("hardware-configuration");
        let noticed = if is_early {
            recorder.place("startup")
        } else {
            place
        };
        let mut events = recorder.stop().events;
        assert!(matches!(end_of_events(&events), SessionEnd::Stopped(_)));
        events[place]["camera_ids"] = json!(["SYN-LEFT", "SYN-TOP"]);
        let expected = contradiction(noticed + 1, Conflict::Settings);
        assert_eq!(end_of_events(&events), expected, "{is_early}");
    }
}

#[test]
fn two_recordings_cannot_have_the_same_file() {
    let run = "/data/record-20300102T030405.000006Z";
    let line = line_of("request/3") + 1;
    let check = |second: String, conflict| {
        let log = text(&example()).replace(&format!("{run}/clip-000002.h5"), &second);
        assert_eq!(end_of(log), contradiction(line, conflict), "{second}");
    };
    let same = format!("{run}/clip-000001.h5");
    check(same.clone(), Conflict::RepeatedAcceptance);
    for other_spelling in [
        format!("{run}/./clip-000001.h5"),
        format!("{run}//clip-000001.h5"),
        format!("/..{same}"),
    ] {
        check(other_spelling, Conflict::RunDirectory);
    }
    for unusual in [
        "clip-000003.incomplete.h5",
        "clip.incomplete",
        ".h5",
        "..",
        "effective-session.toml",
        "clip\\u0000.h5",
    ] {
        check(format!("{run}/{unusual}"), Conflict::RecordingPath);
    }

    let path_of = |place| example()[line_of(place)]["path"].clone();
    let stored = path_of("writer-complete/0");
    let reserved = example()[line_of("segment-incomplete/0")]["event_id"].clone();
    let of_another = json!(stored.as_str().unwrap().replace(".h5", ".incomplete.h5"));
    let own = path_of("segment-incomplete/0");
    let directory = json!(format!("{}/", own.as_str().unwrap()));
    for place in ["segment-incomplete/0", "segment-incomplete-queued/0"] {
        for path in [&stored, &reserved, &of_another, &directory] {
            assert_eq!(
                end_of_events(&changed(place, "path", path.clone())),
                contradiction(line_of(place) + 1, Conflict::RecordingPath),
                "{place} {path}"
            );
        }
    }
}

#[test]
fn a_capture_is_not_valid_if_its_acknowledgement_failed() {
    let verdict = contradiction(line_of("frame-loss/0") + 1, Conflict::Verdict);
    for (place, key, value) in [
        ("acknowledgement/1", "low_completed_ns", json!(0)),
        ("acknowledgement/1", "repeated_failure", json!(true)),
        ("frame-loss/0", "repeated_failure", json!(true)),
    ] {
        let end = end_of_events(&changed(place, key, value));
        assert_eq!(end, verdict, "{place} {key}");
    }

    let mut events = example();
    events[line_of("acknowledgement/1")]["failure"] = json!("output stayed high");
    assert_eq!(
        end_of_events(&events),
        contradiction(line_of("frame-loss/0") + 1, Conflict::Verdict)
    );

    let mut events = example();
    let verdict = line_of("frame-loss/0");
    let mut late = events[line_of("acknowledgement/1")].clone();
    late["phase"] = json!("low-failed");
    events.insert(verdict + 1, late);
    assert_eq!(
        end_of_events(&events),
        contradiction(verdict + 2, Conflict::Verdict)
    );
}

#[test]
fn a_capture_with_losses_is_not_valid() {
    let line = line_of("frame-loss/0");
    for (key, value) in [
        ("losses", json!(["kind=corrupt_frame; camera=SYN-LEFT"])),
        ("losses_omitted", json!(1)),
    ] {
        let mut events = example();
        events[line][key] = value;
        let end = end_of_events(&events);
        assert_eq!(end, contradiction(line + 1, Conflict::Verdict), "{key}");
    }
}

/// Nobody can know which of the two is the truth.
#[test]
fn a_recording_gets_only_one_result() {
    let mut events = example();
    let result = line_of("segment-incomplete/0");
    let mut failure = events[line_of("writer-failure/0")].clone();
    for key in [
        "event_id",
        "capture_acquisition_index",
        "configuration_revision",
        "acquisition_index",
    ] {
        failure[key] = events[result][key].clone();
    }
    events.insert(result, failure);
    let expected = contradiction(result + 2, Conflict::Place);
    assert_eq!(end_of_events(&events), expected);
}

#[test]
fn a_count_of_one_is_in_the_singular() {
    let text = |summary| count("rejected request", summary, 2).to_string();
    assert_eq!(
        text(1),
        "counts 1 rejected request, but the lines before it have 2"
    );
    assert_eq!(
        text(0),
        "counts 0 rejected requests, but the lines before it have 2"
    );
}

#[test]
fn an_explicitly_shortened_unknown_event_is_incomplete() {
    let log = SESSION.replacen(
        r#""lifecycle""#,
        r#""lens-changed","details_omitted":true"#,
        1,
    );
    assert_eq!(
        end_of(&log),
        SessionEnd::Unknown(UnknownEnd::Unreadable { line: 8 })
    );
    // It can still be inspected.
    let record = LogReader::new(log.as_bytes()).nth(7).unwrap();
    let record = record.content.unwrap();
    assert_eq!(record.name, "lens-changed");
    assert_eq!(record.fields["state"], "hardware-ready");
    assert!(matches!(record.body, Decoded::Invalid(_)));
}

#[derive(Clone, Copy, Debug)]
enum Step {
    /// A recording is captured before the next request.
    Accept,
    Reject,
    /// The first recording that is written gets its result.
    Finish,
    FailToStore,
    Lose,
    Recover,
    ApplySettings,
    InterruptKey,
}

/// Every step is left out if the recorder could not take it then.
fn session(run: u32, steps: &[Step]) -> (Vec<Value>, RecordingSummary) {
    let mut recorder = Recorder::of_run(run);
    recorder.open();
    let mut is_stopping = false;
    for (number, step) in steps.iter().enumerate() {
        match step {
            Step::Reject => recorder.reject(),
            Step::Finish => recorder.finish(None),
            Step::FailToStore => recorder.finish(Some("not stored")),
            Step::Lose => recorder.finish(Some("lost")),
            Step::InterruptKey => {
                recorder.emit("shutdown-requested", json!({"reason": "ctrl-c"}));
                is_stopping = true;
            }
            _ if is_stopping => {}
            Step::Accept => {
                recorder.capture(number % 3 > 0);
                recorder.accept();
            }
            Step::Recover => recorder.recover(),
            Step::ApplySettings => {
                recorder.capture(true);
                recorder.apply_settings([number as u64, 30]);
            }
        }
    }
    let recorder = recorder.stop();
    (recorder.events, recorder.summary)
}

#[test]
fn an_unusual_but_honest_session_has_a_known_outcome() {
    use Step::*;
    for (what, steps) in [
        ("nothing was requested", vec![]),
        ("a second Ctrl+C", vec![Accept, InterruptKey, InterruptKey]),
        ("only rejected requests", vec![Reject, Reject]),
        ("two recoveries in a row", vec![Recover, Recover, Accept]),
        (
            "recordings that are finished after a recovery",
            vec![Accept, Accept, Recover, Accept, Finish, Finish],
        ),
        ("a recording without any result", vec![Accept, Accept, Lose]),
        (
            "a full disk",
            vec![Accept, Accept, FailToStore, InterruptKey],
        ),
        (
            "a recording that is finished after a change of settings",
            vec![Accept, ApplySettings, Finish, Accept, Recover],
        ),
    ] {
        let (events, summary) = session(3, &steps);
        assert_eq!(
            end_of_events(&events),
            SessionEnd::Stopped(summary),
            "{what}"
        );
    }
}

#[test]
fn a_writer_failure_after_giving_up_recovery_is_reported_too() {
    for (failed, writer_first) in [(false, false), (true, false), (true, true), (false, true)] {
        let mut recorder = Recorder::new();
        recorder.open();
        recorder.accept();
        recorder.fail();
        if writer_first {
            recorder.finish(Some("not stored"));
        }
        if failed {
            recorder.emit("recovery-failed", json!({"message": "cannot reopen"}));
        } else {
            recorder.emit(
                "recovery-cancelled",
                json!({"reason": "acquisition-integrity-fault"}),
            );
        }
        if writer_first {
            recorder.emit(
                "failure",
                json!({"error_type": "publication", "message": "writer failed"}),
            );
        } else {
            recorder.finish(Some("not stored"));
        }
        let session = recorder.end_closed();
        let log = session.log();
        let mut reader = LogReader::new(log.as_bytes());
        reader.by_ref().for_each(drop);
        assert_eq!(reader.session_end(), SessionEnd::Stopped(session.summary));
        let message = reader.reported_trouble().unwrap();
        let recovery = if failed {
            "cannot reopen"
        } else {
            "gave up its recovery"
        };
        assert!(message.contains(recovery), "{message}");
        assert!(message.contains("No space left on device"), "{message}");
    }
}

#[test]
fn a_session_that_ends_before_its_cameras_open_has_a_known_outcome() {
    let unused = json!({"acknowledgement_output": "not-opened", "frame_triggers_stopped": null});
    let mut recorder = Recorder::new();
    recorder.emit("cleanup-failure", json!({}));
    recorder.emit("failure", json!({}));
    let events = recorder.end(unused).events;
    let nothing = SessionEnd::Stopped(RecordingSummary::default());
    assert_eq!(end_of_events(&events), nothing);

    // The same after a fault, when the cameras do not come back.
    let mut recorder = Recorder::new();
    recorder.open();
    recorder.fail();
    recorder.restart();
    recorder.emit("recovery-failed", json!({}));
    assert_eq!(end_of_events(&recorder.end(json!({})).events), nothing);
}

#[test]
fn events_of_two_threads_may_have_their_times_in_another_order() {
    let (mut events, summary) = session(3, &[Step::Reject, Step::Reject]);
    let first = events.iter().position(|event| event["event"] == "request");
    let [one, other] = &mut events[first.unwrap()..][..2] else {
        unreachable!()
    };
    std::mem::swap(&mut one["monotonic_ns"], &mut other["monotonic_ns"]);
    assert_eq!(end_of_events(&events), SessionEnd::Stopped(summary));
}

fn any_steps() -> impl Strategy<Value = Vec<Step>> {
    let step = prop_oneof![
        4 => Just(Step::Accept),
        2 => Just(Step::Reject),
        4 => Just(Step::Finish),
        1 => Just(Step::FailToStore),
        1 => Just(Step::Lose),
        1 => Just(Step::Recover),
        1 => Just(Step::ApplySettings),
        1 => Just(Step::InterruptKey),
    ];
    prop::collection::vec(step, 0..16)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn every_honest_session_has_a_known_outcome(steps in any_steps()) {
        let (events, summary) = session(3, &steps);
        prop_assert_eq!(end_of_events(&events), SessionEnd::Stopped(summary));
    }

    #[test]
    fn two_sessions_never_pass_for_one(
        first in any_steps(),
        second in any_steps(),
        cuts in any::<(prop::sample::Index, prop::sample::Index)>(),
    ) {
        let (first, _) = session(3, &first);
        let (second, _) = session(4, &second);
        // The second one still has a line that names its run.
        let names_run = |event: &Value| event.to_string().contains("/record-0004");
        let last = second.iter().rposition(names_run).unwrap();
        let joined = [
            &first[..=cuts.0.index(first.len() - 1)],
            &second[1 + cuts.1.index(last)..],
        ]
        .concat();
        prop_assert!(matches!(end_of_events(&joined), SessionEnd::Unknown(_)));
    }

    #[test]
    fn a_wrong_count_is_never_believed(
        steps in any_steps(),
        results in prop::array::uniform5(0_u64..6),
    ) {
        let (mut events, summary) = session(3, &steps);
        let [valid, invalid, incomplete, failures, rejected] = results;
        let claimed = RecordingSummary {
            saved_valid: valid,
            saved_invalid: invalid,
            incomplete,
            publication_failures: failures,
            rejected,
        };
        events.last_mut().unwrap()["summary"] = serde_json::to_value(claimed).unwrap();
        prop_assert_eq!(
            matches!(end_of_events(&events), SessionEnd::Stopped(_)),
            claimed == summary
        );
    }
}

/// The end of the session only names the first line that is wrong.
#[test]
fn every_contradiction_and_every_recording_can_be_asked_for() {
    let mut recorder = Recorder::new();
    recorder.open();
    for _ in 0..4 {
        recorder.accept();
        recorder.capture(true);
        recorder.finish(None);
    }
    recorder.accept();
    let lines: Vec<_> = (0..recorder.events.len())
        .filter(|&line| recorder.events[line]["event"] == "writer-complete")
        .collect();
    recorder.events[lines[0]]["valid"] = json!(false);
    recorder.events[lines[0]]["failure_cause"] = json!("one frame");
    recorder.events[lines[2]]["path"] = json!("/elsewhere/clip.h5");
    recorder.events.remove(lines[3] - 1);

    let log = text(&recorder.events);
    let mut reader = LogReader::new(log.as_bytes());
    let mut conflicts = Vec::new();
    while let Some(entry) = reader.next() {
        conflicts.extend(reader.conflict().map(|conflict| (entry.line, conflict)));
    }
    let line = |index: usize| lines[index] as u64 + 1;
    let expected = [
        (line(0), Conflict::Verdict),
        (line(2), Conflict::RecordingPath),
        (line(3) - 1, Conflict::Place),
    ];
    assert_eq!(conflicts, expected);
    let results: Vec<_> = reader.recordings().iter().map(|one| one.1).collect();
    use RecordingResult::{Invalid, Unproven, Valid};
    let expected = [Some(Invalid), Some(Valid), None, Some(Unproven), None];
    assert_eq!(results, expected);
}

/// Everything else that is remembered of a session has a fixed size.
#[test]
fn a_flood_of_recordings_or_settings_is_refused_before_it_fills_the_memory() {
    let mut recordings = Recorder::new();
    recordings.open();
    for _ in 0..500 {
        recordings.accept();
        recordings.capture(true);
        recordings.finish(None);
    }
    let mut settings = Recorder::new();
    settings.open();
    for _ in 0..5000 {
        settings.emit_settings([50, 150]);
    }
    for recorder in [recordings.stop(), settings.stop()] {
        let log = text(&recorder.events);
        assert!(matches!(end_of(&log), SessionEnd::Stopped(_)));
        let limits = ReadLimits {
            session_bytes: 50_000,
            ..ReadLimits::default()
        };
        let mut reader = LogReader::with_limits(log.as_bytes(), limits);
        // The lines can still be read.
        assert_eq!(reader.by_ref().count(), recorder.events.len());
        assert_eq!(reader.conflict(), None);
        assert!(reader.recordings().len() < 400);
        let end = SessionEnd::Unknown(UnknownEnd::TooManyRecordings);
        assert_eq!(reader.session_end(), end);
    }
}

/// Each start of the cameras can name other ones, and the recordings after it
/// remember them.
#[test]
fn a_flood_of_cameras_is_refused_before_it_fills_the_memory() {
    let mut recorder = Recorder::new();
    recorder.open();
    recorder.accept();
    let [startup, request] = ["startup", "request"].map(|name| recorder.last(name));
    let mut events = recorder.events;
    let recordings = 50;
    for number in 0..recordings {
        let mut startup = startup.clone();
        let settings = &mut startup["resolved_configuration"];
        for camera in 1..=100 {
            let id = format!("SYN-{number}-{camera}");
            settings[format!("camera{camera}")] = json!({"hardware_id": id});
        }
        startup["camera_count"] = json!(100);
        let mut request = request.clone();
        let path = request["event_id"].as_str().unwrap();
        request["event_id"] = json!(path.replace(".h5", &format!("-{number}.h5")));
        events.extend([startup, request]);
    }
    let read = |session_bytes| {
        let limits = ReadLimits {
            session_bytes,
            ..ReadLimits::default()
        };
        let log = text(&events);
        let mut reader = LogReader::with_limits(log.as_bytes(), limits);
        assert_eq!(reader.by_ref().count(), events.len());
        reader.recordings().len()
    };
    assert_eq!(read(10_000_000), recordings + 1);
    assert!(read(100_000) < 20);
}

/// The lines after the limit are not compared with anything.
#[test]
fn a_reader_that_is_full_does_not_repeat_the_last_contradiction() {
    let mut recorder = Recorder::new();
    recorder.open();
    let first = recorder.events.len();
    recorder.accept();
    recorder.capture(true);
    recorder.finish(None);
    let recorder = recorder.stop();
    // The first line about the recording makes it one too many.
    let mut events = recorder.events;
    events.remove(first);
    let log = text(&events);
    let limits = ReadLimits {
        session_bytes: 100,
        ..ReadLimits::default()
    };
    let mut reader = LogReader::with_limits(log.as_bytes(), limits);
    let mut conflicts = Vec::new();
    while let Some(entry) = reader.next() {
        conflicts.extend(reader.conflict().map(|conflict| (entry.line, conflict)));
    }
    assert_eq!(conflicts, [(first as u64 + 1, Conflict::NeverAccepted)]);
}
