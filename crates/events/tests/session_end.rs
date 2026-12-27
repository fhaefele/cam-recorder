//! When the log of a session proves how it ended.

mod common;

use cam_recorder_events::{Conflict, Decoded, LogReader, RecordingSummary, SessionEnd, UnknownEnd};
use common::SESSION;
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

fn text(events: &[Value]) -> String {
    events.iter().map(|event| format!("{event}\n")).collect()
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
    let revision = "configuration_revision";
    check(request, revision, json!(1), next, Conflict::Acceptance);
    let last = "shutdown-complete/0";
    check("lifecycle/0", revision, json!(7), last, Conflict::Revision);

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
        ("frame-loss/0", "saved_invalid", Conflict::Verdict),
        ("segment-incomplete/0", "incomplete", Conflict::Result),
        ("writer-failure/0", "publication_failures", Conflict::Result),
        // It is stored, so nothing can still be on its way.
        (
            "segment-incomplete-queued/0",
            "saved_invalid",
            Conflict::Result,
        ),
        ("writer-start/0", "saved_invalid", Conflict::Result),
    ] {
        let end = end_with(place, counted_as);
        assert_eq!(end, contradiction(last + 1, conflict), "{place}");
    }
}

/// Each of them says something that a stored recording needs.
#[test]
fn a_stored_recording_was_captured_and_judged() {
    let stored = line_of("writer-complete/0");
    for missing in ["capture-complete/0", "frame-loss/0"] {
        let mut events = example();
        let removed = events.remove(line_of(missing));
        assert_eq!(removed["event_id"], events[stored - 1]["event_id"]);
        // One line less, but lines count from 1.
        let expected = contradiction(stored, Conflict::NoVerdict);
        assert_eq!(end_of_events(&events), expected, "{missing}");
    }
}

/// Whichever of the two is right, the recording has only one number of frames.
#[test]
fn a_capture_cannot_be_complete_with_other_frame_counts() {
    let captured = line_of("capture-complete/0");
    let stored = line_of("writer-complete/0");
    let judged = line_of("frame-loss/0");
    assert!(captured < judged && judged < stored);
    let whole = end_of_events(&example());
    for place in [captured + 1, judged + 1, stored + 1] {
        let with = |counts: Value| {
            let mut events = example();
            let mut second = events[captured].clone();
            second["frame_counts"] = counts;
            events.insert(place, second);
            end_of_events(&events)
        };
        let expected = contradiction(place + 1, Conflict::FrameCounts);
        for counts in [
            json!({"SYN-LEFT": 199, "SYN-RIGHT": 199}),
            json!({"SYN-LEFT": 200, "SYN-RIGHT": 199}),
            json!({"SYN-LEFT": 200}),
        ] {
            assert_eq!(with(counts.clone()), expected, "{place} {counts}");
        }
        // The same event again says nothing new.
        let same = with(json!({"SYN-RIGHT": 200, "SYN-LEFT": 200}));
        assert_eq!(same, whole, "{place}");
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
        ("acknowledgement/1", "phase", json!("low-failed")),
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
    late["failure"] = json!("output stayed high");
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

/// The recorder can store what is left after a failed attempt.
#[test]
fn a_recording_can_get_a_result_after_a_failure() {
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
    let end = end_of_events(&events);
    assert!(matches!(end, SessionEnd::Stopped(_)), "{end:?}");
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
fn a_missing_or_repeated_event_is_noticed_by_those_that_need_it() {
    let once = ["startup", "request", "recovery-restarting"];
    let results = ["writer-complete", "writer-failure", "segment-incomplete"];
    let events = example();
    let mut needed = 0;
    for (at, event) in events.iter().enumerate() {
        let name = event["event"].as_str().unwrap();
        let is_verdict = event["phase"] == "segment-summary";
        if !(once.contains(&name) || results.contains(&name) || is_verdict) {
            continue;
        }
        needed += 1;
        let mut missing = events.clone();
        missing.remove(at);
        let mut renamed = events.clone();
        renamed[at]["event"] = format!("{name}~").into();
        for log in [missing, renamed] {
            // A failure counts like a recording without a result.
            let is_known = matches!(end_of_events(&log), SessionEnd::Stopped(_));
            assert_eq!(is_known, name == "writer-failure", "{event}");
        }
        let mut repeated = events.clone();
        repeated.insert(at, event.clone());
        let is_known = matches!(end_of_events(&repeated), SessionEnd::Stopped(_));
        assert_eq!(is_known, !once.contains(&name), "{event}");
    }
    assert_eq!(needed, 15);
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

/// Writes the log of a session like a recorder and counts for itself what
/// becomes of the requests.
struct Recorder {
    run: u32,
    events: Vec<Value>,
    now: u64,
    acquisition: u64,
    revision: u64,
    accepted: u64,
    /// The recordings that are not finished, with what they were accepted with.
    unfinished: Vec<(String, u64, u64)>,
    summary: RecordingSummary,
}

impl Recorder {
    fn new(run: u32) -> Self {
        let mut recorder = Self {
            run,
            events: Vec::new(),
            now: 50,
            acquisition: 1,
            revision: 0,
            accepted: 0,
            unfinished: Vec::new(),
            summary: RecordingSummary::default(),
        };
        let directory = recorder.directory();
        recorder.emit("session-start", json!({"run_directory": directory}));
        recorder
    }

    /// As the events have it that resolve symbolic links.
    fn directory(&self) -> String {
        format!("/mnt/disk7/record-{:04}", self.run)
    }

    /// As the operator configured it.
    fn file(&self, name: &str) -> String {
        format!("/data/record-{:04}/{name}", self.run)
    }

    fn emit(&mut self, name: &str, facts: Value) {
        let with_facts = |event: &&Value| {
            let phase = facts.get("phase");
            event["event"] == name && (phase.is_none() || event.get("phase") == phase)
        };
        let example = example();
        let mut event = example.iter().find(with_facts).unwrap().clone();
        self.now += 7;
        event["monotonic_ns"] = self.now.into();
        event["acquisition_index"] = self.acquisition.into();
        event["configuration_revision"] = self.revision.into();
        for (key, value) in facts.as_object().unwrap() {
            event[key] = value.clone();
        }
        self.events.push(event);
    }

    fn emit_for(
        &mut self,
        (id, acquisition, revision): &(String, u64, u64),
        name: &str,
        facts: Value,
    ) {
        let mut facts = facts;
        facts["event_id"] = id.clone().into();
        facts["capture_acquisition_index"] = (*acquisition).into();
        facts["configuration_revision"] = (*revision).into();
        self.emit(name, facts);
    }

    fn start_acquisition(&mut self) {
        let settings = self.file("effective-session.toml");
        let directory = self.directory();
        self.emit(
            "startup",
            json!({"run_directory": directory, "effective_configuration_path": settings,
                "run_id": format!("{:032x}", self.run)}),
        );
        if self.acquisition == 1 {
            self.emit("preview-ready", json!({"run_directory": directory}));
        }
    }

    fn accept(&mut self) {
        self.accepted += 1;
        let id = self.file(&format!("clip-{:04}.h5", self.accepted));
        let recording = (id, self.acquisition, self.revision);
        self.emit_for(&recording, "request", json!({}));
        self.emit_for(&recording, "acknowledgement", json!({}));
        self.unfinished.push(recording);
    }

    fn reject(&mut self) {
        let mut rejected = example()
            .into_iter()
            .find(|event| event["event"] == "request" && event["decision"] != "accepted")
            .unwrap();
        self.now += 7;
        rejected["monotonic_ns"] = self.now.into();
        rejected["acquisition_index"] = self.acquisition.into();
        rejected["configuration_revision"] = self.revision.into();
        self.events.push(rejected);
        self.summary.rejected += 1;
    }

    /// The first unfinished recording gets a result.
    fn finish(&mut self, result: Finish) {
        if self.unfinished.is_empty() {
            return;
        }
        let recording = self.unfinished.remove(0);
        let path = recording.0.clone();
        let incomplete = path.replace(".h5", ".incomplete.h5");
        match result {
            Finish::Valid | Finish::Invalid => {
                let valid = result == Finish::Valid;
                let cause = if valid {
                    json!(null)
                } else {
                    json!("frames lost")
                };
                self.emit_for(&recording, "capture-complete", json!({}));
                self.emit_for(
                    &recording,
                    "frame-loss",
                    json!({"phase": "segment-summary", "valid": valid, "losses": []}),
                );
                self.emit_for(&recording, "writer-start", json!({"path": path}));
                self.emit_for(
                    &recording,
                    "writer-complete",
                    json!({"path": path, "valid": valid, "failure_cause": cause}),
                );
                if valid {
                    self.summary.saved_valid += 1;
                } else {
                    self.summary.saved_invalid += 1;
                }
            }
            Finish::Incomplete => {
                self.emit_for(
                    &recording,
                    "segment-incomplete",
                    json!({"path": incomplete}),
                );
                self.summary.incomplete += 1;
            }
            Finish::Failed => {
                self.emit_for(&recording, "writer-failure", json!({}));
                self.summary.publication_failures += 1;
            }
        }
        self.emit_for(&recording, "capacity-released", json!({}));
    }

    fn recover(&mut self) {
        self.emit("recovery-started", json!({}));
        self.emit(
            "recovery-restarting",
            json!({"next_acquisition_index": self.acquisition + 1}),
        );
        self.acquisition += 1;
        self.emit("recovery-retry", json!({}));
        self.start_acquisition();
        self.emit("recovery-complete", json!({}));
    }

    fn apply_settings(&mut self) {
        self.revision += 1;
        let snapshot = self.file(&format!("effective-session-{:04}.toml", self.revision));
        self.emit("configuration-applied", json!({"snapshot": snapshot}));
    }

    /// Recordings without a result count as failed.
    fn stop(mut self) -> (Vec<Value>, RecordingSummary) {
        self.summary.publication_failures += self.unfinished.len() as u64;
        let summary = json!({"accepted": self.accepted,
            "saved_valid": self.summary.saved_valid,
            "saved_invalid": self.summary.saved_invalid,
            "incomplete": self.summary.incomplete,
            "publication_failures": self.summary.publication_failures,
            "rejected": self.summary.rejected});
        self.emit("shutdown-complete", json!({"summary": summary}));
        (self.events, self.summary)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Finish {
    Valid,
    Invalid,
    Incomplete,
    Failed,
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Accept,
    Reject,
    Finish(Finish),
    Recover,
    ApplySettings,
    InterruptKey,
}

fn session(run: u32, steps: &[Step]) -> (Vec<Value>, RecordingSummary) {
    let mut recorder = Recorder::new(run);
    recorder.start_acquisition();
    for step in steps {
        match step {
            Step::Accept => recorder.accept(),
            Step::Reject => recorder.reject(),
            Step::Finish(result) => recorder.finish(*result),
            Step::Recover => recorder.recover(),
            Step::ApplySettings => recorder.apply_settings(),
            Step::InterruptKey => recorder.emit("shutdown-requested", json!({"reason": "ctrl-c"})),
        }
    }
    recorder.stop()
}

#[test]
fn an_unusual_but_honest_session_has_a_known_outcome() {
    use Step::*;
    for (what, steps) in [
        ("nothing was requested", vec![]),
        (
            "a second Ctrl+C",
            vec![
                Accept,
                InterruptKey,
                InterruptKey,
                Finish(self::Finish::Valid),
            ],
        ),
        ("only rejected requests", vec![Reject, Reject]),
        (
            "two recoveries in a row",
            vec![Recover, Recover, Accept, Finish(self::Finish::Valid)],
        ),
        (
            "a recording that is finished after a recovery",
            vec![
                Accept,
                Recover,
                Accept,
                Finish(self::Finish::Incomplete),
                Finish(self::Finish::Valid),
            ],
        ),
        ("a recording without any result", vec![Accept, InterruptKey]),
        (
            "a full disk",
            vec![Accept, Finish(self::Finish::Failed), InterruptKey],
        ),
        (
            "a recording that is finished after a change of settings",
            vec![
                Accept,
                ApplySettings,
                Finish(self::Finish::Invalid),
                Accept,
                Recover,
            ],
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
fn a_session_that_ends_before_its_cameras_open_has_a_known_outcome() {
    let mut recorder = Recorder::new(3);
    recorder.emit("cleanup-failure", json!({}));
    recorder.emit("failure", json!({}));
    let (events, summary) = recorder.stop();
    assert_eq!(summary, RecordingSummary::default());
    assert_eq!(end_of_events(&events), SessionEnd::Stopped(summary));

    // The same after a fault, when the cameras do not come back.
    let mut recorder = Recorder::new(3);
    recorder.start_acquisition();
    recorder.emit("recovery-restarting", json!({"next_acquisition_index": 2}));
    recorder.acquisition = 2;
    recorder.emit("recovery-failed", json!({}));
    let (events, summary) = recorder.stop();
    assert_eq!(end_of_events(&events), SessionEnd::Stopped(summary));
}

#[test]
fn events_of_two_threads_may_have_their_times_in_another_order() {
    let (mut events, summary) = session(3, &[Step::Reject, Step::Reject]);
    let late = events[3]["monotonic_ns"].clone();
    events[3]["monotonic_ns"] = events[4]["monotonic_ns"].clone();
    events[4]["monotonic_ns"] = late;
    assert_eq!(end_of_events(&events), SessionEnd::Stopped(summary));
}

fn any_steps() -> impl Strategy<Value = Vec<Step>> {
    let finish = prop::sample::select(&[
        Finish::Valid,
        Finish::Invalid,
        Finish::Incomplete,
        Finish::Failed,
    ]);
    let step = prop_oneof![
        4 => Just(Step::Accept),
        2 => Just(Step::Reject),
        4 => finish.prop_map(Step::Finish),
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

#[test]
fn a_flood_of_recordings_is_refused_before_it_fills_the_memory() {
    let request = &example()[line_of("request/0")];
    let mut log = text(&example()[..=line_of("request/0")]);
    for number in 0..40 {
        let mut request = request.clone();
        let id = request["event_id"].as_str().unwrap();
        let long = format!("{}{number}.h5", "x".repeat(900_000));
        request["event_id"] = json!(id.replace("clip-000001.h5", &long));
        log += &text(&[request]);
    }
    let end = SessionEnd::Unknown(UnknownEnd::TooManyRecordings);
    assert_eq!(end_of(log), end);
}
