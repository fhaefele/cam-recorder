mod common;

use cam_recorder_events::{
    AcknowledgementOutput, CleanupFailure, CleanupStage, ColorChoice, Diagnostic, DrainReason,
    ErrorType, Event, EventBody, EventRenderer, Failure, Fault, FaultEvidence, IntegrityFault,
    LogReader, Outcome, RecordStatus, RecordingSummary, SegmentRef, SessionEnd, SessionFailure,
    ShutdownRequested, StatusStream, StopReason, Stopped, Style, Validity, deliver_failure,
    deliver_report, usage_error_event,
};
#[cfg(unix)]
use common::pipe;
use common::{RUN, Recorder, SESSION, event, events, log_with, read_stream};
use serde_json::{Value, json};
#[cfg(target_os = "linux")]
use std::io::Read;
#[cfg(unix)]
use std::{
    fs::File,
    time::{Duration, Instant},
};
use std::{
    io::{self, Write},
    num::NonZeroU64,
    slice,
};

/// An output whose driver has a message that would clear the terminal.
struct Broken(io::ErrorKind);

impl Broken {
    fn error(&self) -> io::Error {
        io::Error::new(self.0, "disk\n\x1b[2J\u{9b}2J")
    }
}

impl Write for Broken {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(self.error())
    }

    fn flush(&mut self) -> io::Result<()> {
        Err(self.error())
    }
}

#[test]
fn a_reader_that_leaves_early_does_not_change_the_result_of_a_report() {
    for outcome in [Outcome::Ok, Outcome::HardwareUnavailable] {
        let mut errors = Vec::new();
        let mut closed = Broken(io::ErrorKind::BrokenPipe);
        let code = deliver_report(outcome, b"report\n", &mut closed, &mut errors);
        assert_eq!(code, outcome.exit_code());
        assert!(errors.is_empty());
    }
}

#[test]
fn a_report_that_cannot_be_stored_is_an_error() {
    for (outcome, expected) in [(Outcome::Ok, 1), (Outcome::DiscoveryFailed, 3)] {
        let mut errors = Vec::new();
        let mut full = Broken(io::ErrorKind::StorageFull);
        let code = deliver_report(outcome, b"report\n", &mut full, &mut errors);
        assert_eq!(code, expected);
        assert_eq!(
            String::from_utf8(errors).unwrap(),
            "Cannot write the output: disk\\n\\u{1b}[2J\\u{9b}2J\n"
        );

        let mut nowhere = Broken(io::ErrorKind::StorageFull);
        assert_eq!(
            deliver_report(outcome, b"report\n", &mut full, &mut nowhere),
            expected
        );
    }
}

#[test]
fn a_failure_is_one_line_for_people_and_a_document_for_programs() {
    let failure = Failure::new(
        Outcome::DiscoveryFailed,
        "Hardware discovery failed",
        "driver\nsays é",
    )
    .with_diagnostic(Diagnostic::new().with("board", 0_u64));
    let deliver = |machine, choice| {
        let (mut output, mut errors) = (Vec::new(), Vec::new());
        let terminal = tempfile::tempfile().unwrap();
        let style = Style::for_stream(choice, &terminal);
        let code = deliver_failure(&failure, machine, style, &mut output, &mut errors);
        assert_eq!(code, 3);
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (text(output), text(errors))
    };

    let (output, errors) = deliver(false, ColorChoice::Always);
    assert_eq!(output, "");
    assert_eq!(
        errors,
        "\x1b[31mHardware discovery failed:\x1b[0m driver\\nsays é\n"
    );
    let (output, errors) = deliver(true, ColorChoice::Auto);
    assert_eq!(errors, "Hardware discovery failed: driver\\nsays é\n");
    assert!(output.is_ascii() && output.ends_with("}\n"));
    assert_eq!(
        serde_json::from_str::<Value>(&output).unwrap(),
        json!({
            "command_version": 1, "code": "discovery_failed", "severity": "error", "exit_code": 3,
            "error": {
                "message": "Hardware discovery failed: driver\nsays é",
                "diagnostic": {"board": 0},
            },
        })
    );
}

#[test]
fn a_label_cannot_control_the_terminal() {
    let deliver = |failure: &Failure| {
        let (mut output, mut errors) = (Vec::new(), Vec::new());
        deliver_failure(failure, false, Style::PLAIN, &mut output, &mut errors);
        String::from_utf8(errors).unwrap()
    };
    let label = "Cannot open /data/a\nb\u{9b}2J";
    let mut failure = Failure::new(Outcome::ResourcesUnavailable, label, "gone");
    assert_eq!(
        deliver(&failure),
        "Cannot open /data/a\\nb\\u{9b}2J: gone\n"
    );
    failure.reason = None;
    assert_eq!(deliver(&failure), "Cannot open /data/a\\nb\\u{9b}2J\n");
}

/// Shows a session and returns stdout and stderr.
fn show(
    status: impl FnOnce(StatusStream, StatusStream) -> RecordStatus,
    session: impl FnOnce(&mut RecordStatus),
) -> (String, String) {
    let [(output, to_output), (errors, to_errors)] = [read_stream(), read_stream()];
    let mut status = status(to_output, to_errors);
    session(&mut status);
    status.close();
    (output.join().unwrap(), errors.join().unwrap())
}

fn clip(number: usize) -> String {
    format!("{RUN}/clip-{number:06}.h5")
}

/// The first event of the example session with that name about that clip, or about
/// none if it is empty.
fn example(name: &str, clip: &str) -> Value {
    let name = format!("{{\"event\":\"{name}\"");
    // A refused request can name a clip too.
    let is_refused = |line: &str| name.contains("request") && !line.contains("\"accepted\"");
    let line = SESSION
        .lines()
        .find(|line| line.starts_with(&name) && line.contains(clip) && !is_refused(line));
    serde_json::from_str(line.unwrap()).unwrap()
}

/// The same event about another clip in the first acquisition.
fn adapted(event: &Value, from: &str, number: usize) -> Value {
    let text = event.to_string();
    let to = format!("clip-{number:06}");
    let mut event: Value = serde_json::from_str(&text.replace(from, &to)).unwrap();
    event["acquisition_index"] = json!(1);
    event["configuration_revision"] = json!(0);
    if event.get("capture_acquisition_index").is_some() {
        event["capture_acquisition_index"] = json!(1);
    }
    event
}

fn session_with(results: &[&str]) -> Vec<Event> {
    events(&log_with(results))
}

fn show_all(status: &mut RecordStatus, events: &[Event]) {
    for event in events {
        status.event(event);
    }
}

fn text_status(output: StatusStream, errors: StatusStream) -> RecordStatus {
    let renderer = EventRenderer::new(Style::PLAIN, false);
    RecordStatus::text(output, errors, renderer, Style::PLAIN)
}

fn json_lines(text: &str) -> Vec<Value> {
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn a_client_gets_the_documented_events_and_one_final_verdict() {
    let paths = [clip(1), clip(2)];
    let mut session = events(SESSION);
    session.retain(|event| !["failure", "recovery-failed"].contains(&event.body.name()));
    let (output, errors) = show(RecordStatus::json, |status| {
        show_all(status, &session);
        let outcome = status.finished(Some(RUN), &paths);
        assert_eq!(outcome, Outcome::PublicationFailed);
    });
    assert_eq!(
        errors,
        format!(
            "Not every recording is valid: 3 of 4 in {RUN}\n  \
             clip-000002.h5: invalid\n  clip-000003.h5: incomplete\n  \
             clip-000004.h5: publication failed\n"
        )
    );
    let lines = json_lines(&output);
    let names: Vec<_> = lines
        .iter()
        .map(|line| line["event"].as_str().unwrap())
        .collect();
    for hidden in [
        "integrity-counters",
        "camera-timing",
        "hardware-configuration",
        "writer-start",
        "acquisition-stopped",
        "tuning-unlocked",
    ] {
        assert!(!names.contains(&hidden), "{hidden}");
    }
    let count = |name| names.iter().filter(|&&seen| seen == name).count();
    // Only the failed acknowledgement and the invalid segment.
    assert_eq!((count("acknowledgement"), count("frame-loss")), (1, 1));
    assert_eq!((count("request"), count("trigger-eligibility")), (6, 1));
    assert_eq!(names[names.len() - 2..], ["shutdown-complete", "finished"]);
    assert_eq!(
        lines[lines.len() - 1],
        json!({
            "event": "finished", "event_version": 2, "command_version": 1,
            "code": "publication_failed", "severity": "error", "exit_code": 1,
            "run_directory": RUN, "artifact_paths": paths,
            "summary": {"accepted": 4, "saved_valid": 1, "saved_invalid": 1, "incomplete": 1,
                "publication_failures": 1, "rejected": 2},
        })
    );
}

#[test]
fn readiness_is_only_told_if_something_can_be_requested() {
    let mut startup = event("startup");
    let EventBody::Startup(facts) = &mut startup.body else {
        unreachable!()
    };
    facts.keyboard_binding = None;
    facts.front_gpio_enabled = false;
    let shown = |status: fn(StatusStream, StatusStream) -> RecordStatus| {
        show(status, |status| {
            status.event(&startup);
            status.event(&event("trigger-eligibility"));
        })
        .0
    };
    assert_eq!(json_lines(&shown(RecordStatus::json)).len(), 1);
    let text = shown(text_status);
    assert!(text.contains("Recording Triggers: none enabled\n"));
    assert!(!text.contains("Ready for a Recording Trigger"));
}

#[test]
fn an_error_ends_both_streams_with_the_totals_if_there_are_any() {
    let failure = Failure::new(Outcome::PublicationFailed, "Recording failed", "disk full");
    // The session failed before it could tell its totals itself.
    let mut events = session_with(&["valid", "not stored", "?"]);
    events.pop();
    let session = |status: &mut RecordStatus| {
        show_all(status, &events);
        assert_eq!(status.failed(&failure), Outcome::PublicationFailed);
    };
    let account = format!(
        "Recording failed: disk full\nNot every recording is valid: 2 of 3 in {RUN}\n  \
         clip-000002.h5: publication failed\n  clip-000003.h5: without a known result\n"
    );
    let (output, errors) = show(RecordStatus::json, session);
    assert_eq!(errors, account);
    let last = json_lines(&output).pop().unwrap();
    assert_eq!(last["event"], "error");
    assert_eq!(last["code"], "publication_failed");
    assert_eq!(last["message"], "Recording failed: disk full");
    assert_eq!(last["summary"]["accepted"], 3);

    let (output, errors) = show(text_status, session);
    assert_eq!(errors, account);
    let totals = "Session stopped  3 accepted, 1 saved valid, 0 saved invalid, 0 incomplete, \
                  2 publication failures, 0 rejected\n";
    assert!(output.ends_with(totals), "{output}");

    let (output, _) = show(RecordStatus::json, |status| {
        status.failed(&failure);
    });
    assert_eq!(json_lines(&output)[0].get("summary"), None);
}

#[test]
fn an_operator_can_follow_a_session() {
    let (output, _) = show(text_status, |status| {
        show_all(status, &events(SESSION));
    });
    let expected = "\
Recording session
  Configuration: /etc/syn/séance.toml
  Run directory:  /data/record-20300102T030405.000006Z
  Preview: http://127.0.0.1:8123/
  SSH forwarding: ssh -N -L 8123:127.0.0.1:8123 <camera-host>
  Capture: 2 cameras at 100.0 Hz  /  50 pre + 150 post frames
  Recording Triggers: Ctrl+R, Front GPI0
  Applied SHA-256: abababababababababababababababababababababababababababababababab
  Applied TOML:    /data/record-20300102T030405.000006Z/effective-session.toml
Recording Capacity  0/2 in flight  /  2 slots free
Hardware ready
  Front GPIO: single-ended, pull-up, output not-inverted
  Acknowledgement: GPI1 high / GPO1 NotBypassFrontGPI1
Armed  Ready for a Recording Trigger (Ctrl+C to stop)
Recording Trigger accepted  keyboard  /  /data/record-20300102T030405.000006Z/clip-000001.h5
Recording Capacity  1/2 in flight  /  1 slot free
Recording Trigger declined  front-gpi0  /  capturing post (1/2 in flight)
HDF5 rejection limit reached  rows  /  Further details are in runtime.jsonl
Recording Trigger declined  keyboard  /  recording filename unavailable (clip-000002.h5 exists) (1/2 in flight)
Recording Segment:  /data/record-20300102T030405.000006Z/clip-000001.h5
Recording Capacity  0/2 in flight  /  2 slots free
Recording Trigger accepted  keyboard  /  /data/record-20300102T030405.000006Z/clip-000002.h5
Recording Capacity  1/2 in flight  /  1 slot free
Recording Segment invalid  /data/record-20300102T030405.000006Z/clip-000002.h5  /  Acknowledgement failed: output stayed high
Recording Segment invalid  /data/record-20300102T030405.000006Z/clip-000002.h5  /  kind=corrupt_frame; camera=SYN-LEFT
Saved invalid Recording Segment  /data/record-20300102T030405.000006Z/clip-000002.h5  /  kind=corrupt_frame; camera=SYN-LEFT
";
    assert!(output.starts_with(expected), "{output}");
    for line in [
        "Recovery started. Pending recordings continue writing\n",
        "Incomplete Recording Segment queued  clip-000003.incomplete.h5\n",
        "Preparing for acquisition 2\n",
        "Could not reopen cameras  cameras are not available\n  2 open attempts in 1.5 s",
        "Camera acquisition recovered\n  2 open attempts in 1.5 s",
        "Recovery cancelled\n  2 open attempts in 1.5 s",
        "Acquisition recovery failed  acquisition recovery limit reached\n  2 open attempts in 1.5 s",
        "clip-000004.h5\nRecording Capacity  1/2 in flight  /  1 slot free\n",
        "Cleanup failed  keyboard-terminal-restore: the terminal is gone\n",
    ] {
        assert!(output.contains(line), "{line}{output}");
    }
    let (output, errors) = show(text_status, |status| {
        show_all(status, &session_with(&[]));
        assert_eq!(status.finished(None, &[]), Outcome::Ok);
    });
    assert!(output.ends_with("0 rejected\nNo run directory retained.\n"));
    assert_eq!(errors, "");
}

#[test]
fn fresh_history_does_not_mean_a_recording_slot_is_free() {
    let mut renderer = EventRenderer::new(Style::PLAIN, false);
    assert!(renderer.render(&event("startup")).is_some());
    let mut ready = event("recovery-history-ready");
    assert!(renderer.render(&ready).is_none());
    let EventBody::RecoveryHistoryReady(history) = &mut ready.body else {
        unreachable!()
    };
    history.outstanding_segments = 2;
    assert_eq!(
        renderer.render(&ready).as_deref(),
        Some("Fresh pre-trigger window ready  Waiting for a recording slot")
    );
}

/// Nothing that a session returns is a success if its events do not prove it.
#[test]
fn a_session_that_its_events_do_not_confirm_has_failed() {
    let whole = || session_with(&["valid", "invalid"]);
    let without = |name: &str| {
        let mut events = whole();
        events.retain(|event| event.body.name() != name);
        events
    };
    let with = |place: usize, event: Event| {
        let mut events = whole();
        let place = events.len() - place;
        events.insert(place, event);
        events
    };
    let last = || whole().pop().unwrap();
    let mut wrong_total = whole();
    let EventBody::ShutdownComplete(facts) = &mut wrong_total.last_mut().unwrap().body else {
        unreachable!()
    };
    facts.summary = RecordingSummary {
        saved_valid: 2,
        ..Default::default()
    };
    let mut failure = event("failure");
    (failure.acquisition_index, failure.configuration_revision) =
        (last().acquisition_index, last().configuration_revision);

    let (first, second) = (clip(1), clip(2));
    let both = [first.as_str(), &second];
    let (run, other) = (Some(RUN), Some("/data/other"));
    let cases: [(Vec<Event>, _, &[&str], &str); 13] = [
        (vec![], None, &[], "without its totals"),
        (
            without("shutdown-complete"),
            run,
            &both,
            "without its totals",
        ),
        (
            without("session-start"),
            run,
            &both,
            "does not begin with the start",
        ),
        (without("request"), run, &both, "no line before it accepted"),
        (
            without("writer-complete"),
            run,
            &both,
            "counts 1 valid recording,",
        ),
        (wrong_total, run, &both, "counts 2 valid recordings"),
        (with(0, last()), run, &both, "goes on after the end"),
        (
            with(0, event("lifecycle")),
            run,
            &both,
            "goes on after the end",
        ),
        (
            with(1, failure),
            run,
            &both,
            "ended with an error: HDF5 publication failed",
        ),
        (
            whole(),
            other,
            &both,
            "names /data/other as its run directory",
        ),
        (whole(), None, &both, "names no run directory"),
        (whole(), run, &both[..1], "clip-000002.h5"),
        (whole(), run, &[&second, &first], "clip-000001.h5"),
    ];
    for (events, directory, paths, reason) in cases {
        for status in [RecordStatus::json, text_status] {
            let (output, errors) = show(status, |status| {
                show_all(status, &events);
                let paths: Vec<_> = paths.iter().map(|&path| path.into()).collect();
                assert_eq!(status.finished(directory, &paths).exit_code(), 1);
            });
            let line = errors.lines().next().unwrap();
            assert!(line.starts_with("Recording failed: the session "), "{line}");
            assert!(line.contains(reason), "{line}");
            assert!(!output.contains("\"finished\""));
        }
    }
    show(RecordStatus::json, |status| {
        show_all(status, &whole());
        let paths = [first.clone(), second.clone()];
        assert_eq!(status.finished(run, &paths), Outcome::CaptureInvalid);
    });
}

/// The live session and the reader of its log find the same trouble.
#[test]
fn a_session_that_reports_trouble_itself_is_no_success() {
    // The cameras still run before the operator ends the session.
    let session = session_with(&["valid"]);
    let last = session
        .iter()
        .position(|event| event.body.name() == "shutdown-requested")
        .unwrap();
    // The outcome, and what stderr and the log say.
    let judge = |events: &[Event], run, paths: &[String]| {
        let log: String = events.iter().map(|event| event.to_json() + "\n").collect();
        let mut reader = LogReader::new(log.as_bytes());
        reader.by_ref().for_each(drop);
        let is_whole = matches!(reader.session_end(), SessionEnd::Stopped(_));
        let mut outcome = Outcome::Interrupted;
        let (_, errors) = show(RecordStatus::json, |status| {
            show_all(status, events);
            outcome = status.finished(run, paths);
        });
        let trouble = reader.reported_trouble();
        assert_eq!(outcome == Outcome::Ok, is_whole && trouble.is_none());
        assert!(errors.contains(trouble.unwrap_or_default()), "{errors}");
        trouble.map(|trouble| (outcome, trouble.to_owned()))
    };
    let with = |added: &[EventBody]| {
        let mut events = session.clone();
        let added = added.iter().map(|body| Event {
            body: body.clone(),
            ..session[last].clone()
        });
        events.splice(last..last, added);
        judge(&events, Some(RUN), &[clip(1)])
    };
    let is_told = |trouble: Option<(Outcome, String)>, part: &str| {
        let (outcome, trouble) = trouble.expect(part);
        assert!(trouble.contains(part), "{trouble}");
        outcome
    };

    let body = |name: &str| event(name).body;
    let stop = |reason| EventBody::ShutdownRequested(ShutdownRequested { reason });
    let cleanup = |stage| {
        EventBody::CleanupFailure(CleanupFailure {
            stage,
            error_type: ErrorType::Io,
            message: "it stays open".into(),
        })
    };
    let fault = EventBody::IntegrityFault(Box::new(IntegrityFault {
        segment: None,
        fault: Fault {
            reason: "no frame".into(),
            evidence: FaultEvidence::InvalidObservation {},
        },
    }));
    let acquisition = |faults: &[&str], losses| {
        let EventBody::AcquisitionStopped(mut facts) = body("acquisition-stopped") else {
            unreachable!()
        };
        let evidence = FaultEvidence::InvalidObservation {};
        let faults = faults.iter().map(|&reason| Fault {
            reason: reason.into(),
            evidence: evidence.clone(),
        });
        facts.integrity_faults = faults.collect();
        facts.observation_losses = losses;
        EventBody::AcquisitionStopped(facts)
    };
    let lost = example("frame-loss", "\"phase\":\"observed\"");
    let lost = common::events(&format!("{lost}\n")).remove(0).body;
    let cancelled_by = |reason| {
        let EventBody::RecoveryCancelled(mut facts) = body("recovery-cancelled") else {
            unreachable!()
        };
        facts.reason = reason;
        EventBody::RecoveryCancelled(facts)
    };
    let cancelled = cancelled_by(StopReason::CtrlC);
    let started = body("recovery-started");
    let drained = adapted(&example("publication-drained", ""), "clip-000002", 1);
    let drained = common::events(&format!("{drained}\n")).remove(0).body;
    let EventBody::PublicationDrained(mut facts) = drained else {
        unreachable!()
    };
    facts.reason = DrainReason::WriterFailure;
    let drained_by_failure = EventBody::PublicationDrained(facts);
    for (added, part) in [
        (&[body("failure")][..], "with an error: HDF5 publication"),
        (&[body("recovery-failed")], "with an error: acquisition"),
        (&[cleanup(CleanupStage::HardwareClose)], "it stays open"),
        (&[cleanup(CleanupStage::HardwareStartup)], "it stays open"),
        (&[cleanup(CleanupStage::RuntimeLog)], "it stays open"),
        (
            slice::from_ref(&fault),
            "did not recover from a fault: no frame",
        ),
        (&[stop(StopReason::IntegrityFault)], "did not recover"),
        (&[body("recovery-started")], "did not recover"),
        (&[body("recovery-complete"), fault.clone()], "no frame"),
        (&[acquisition(&[], 2)], "frames were lost"),
        (slice::from_ref(&lost), "a frame was lost"),
        (&[body("recovery-complete"), lost.clone()], "a frame"),
        // Only an operator can want the session to end like that.
        (
            &[cancelled_by(StopReason::IntegrityFault)],
            "gave up its recovery",
        ),
        (
            &[cancelled_by(StopReason::Other("no time".into()))],
            "gave up its recovery",
        ),
        (
            &[started.clone(), cancelled_by(StopReason::IntegrityFault)],
            "gave up its recovery",
        ),
        (
            &[
                started.clone(),
                cancelled_by(StopReason::Other("no time".into())),
            ],
            "gave up its recovery",
        ),
        (
            &[cancelled_by(StopReason::IntegrityFault), fault.clone()],
            "gave up its recovery",
        ),
        // After that, no step of a recovery can come.
        (&[cancelled.clone(), started.clone()], "did not recover"),
        (
            &[
                fault.clone(),
                started.clone(),
                cancelled.clone(),
                body("recovery-history-ready"),
            ],
            "did not recover",
        ),
        // It says that a recovery is needed.
        (&[body("recovery-acquisition-stopped")], "did not recover"),
        (&[body("recovery-history-ready")], "did not recover"),
        (&[drained_by_failure], "a recording could not"),
        (&[acquisition(&["no frame"], 0)], "no frame"),
        (&[stop(StopReason::WriterFailure)], "a recording could not"),
        (&[stop(StopReason::LogFailure)], "its log could not"),
        // The error that ended the session explains the most.
        (&[fault.clone(), body("failure")], "with an error"),
    ] {
        is_told(with(added), part);
    }
    for added in [
        &[cleanup(CleanupStage::TerminalRestore)][..],
        &[fault.clone(), started.clone(), cancelled.clone()],
        &[
            fault.clone(),
            started.clone(),
            cancelled_by(StopReason::Sigterm),
            lost,
            fault.clone(),
        ],
        &[
            fault.clone(),
            started.clone(),
            cancelled_by(StopReason::Sighup),
        ],
        &[
            fault.clone(),
            started.clone(),
            cancelled_by(StopReason::TerminalClosed),
        ],
        &[stop(StopReason::CtrlC)],
        &[stop(StopReason::Other("tests are over".into()))],
        &[body("preview-failure"), body("tuning-operation-failed")],
    ] {
        assert_eq!(with(added), None);
    }

    let failure = |error_type| {
        EventBody::Failure(SessionFailure {
            error_type,
            message: "it broke".into(),
            diagnostic: None,
        })
    };
    // The operator did not wait for the recovery, so the fault was not over.
    for ending in [cancelled.clone(), stop(StopReason::CtrlC)] {
        let outcome = is_told(with(&[fault.clone(), ending]), "did not recover");
        assert_eq!(outcome, Outcome::AcquisitionFailed);
        assert_eq!(outcome.exit_code(), 1);
    }
    // The code is that of a session that ends with such an error.
    for (trouble, outcome) in [
        (fault.clone(), Outcome::AcquisitionFailed),
        (body("recovery-failed"), Outcome::AcquisitionFailed),
        (stop(StopReason::WriterFailure), Outcome::PublicationFailed),
        (stop(StopReason::LogFailure), Outcome::RecordingFailed),
        (body("failure"), Outcome::PublicationFailed),
        (failure(ErrorType::Acquisition), Outcome::AcquisitionFailed),
        (failure(ErrorType::Resources), Outcome::ResourcesUnavailable),
        (failure(ErrorType::Internal), Outcome::RecordingFailed),
        (
            cleanup(CleanupStage::HardwareClose),
            Outcome::RecordingFailed,
        ),
    ] {
        assert_eq!(is_told(with(&[trouble]), ""), outcome);
    }
    // An episode failure has no error type. Prefer a specific session failure,
    // and let a writer failure take precedence over a failure of the log.
    for (first, last, expected) in [
        (
            body("recovery-failed"),
            failure(ErrorType::Io),
            Outcome::RecordingFailed,
        ),
        (
            body("recovery-failed"),
            failure(ErrorType::Publication),
            Outcome::PublicationFailed,
        ),
        (
            failure(ErrorType::Io),
            failure(ErrorType::Publication),
            Outcome::PublicationFailed,
        ),
        (
            stop(StopReason::LogFailure),
            stop(StopReason::WriterFailure),
            Outcome::PublicationFailed,
        ),
    ] {
        for pair in [[first.clone(), last.clone()], [last, first]] {
            assert_eq!(is_told(with(&pair), ""), expected);
        }
    }
    // What could not be written is why it ended, whatever the cameras did.
    for (reason, part, outcome) in [
        (
            StopReason::WriterFailure,
            "a recording could not",
            Outcome::PublicationFailed,
        ),
        (
            StopReason::LogFailure,
            "its log could not",
            Outcome::RecordingFailed,
        ),
    ] {
        for ending in [cancelled_by(reason.clone()), stop(reason)] {
            for troubles in [[fault.clone(), ending.clone()], [ending, fault.clone()]] {
                assert_eq!(is_told(with(&troubles), part), outcome);
            }
        }
    }

    let ended = |results: &[&str], output, triggers, outstanding| {
        let mut events = session_with(results);
        let EventBody::ShutdownComplete(facts) = &mut events.last_mut().unwrap().body else {
            unreachable!()
        };
        facts.stopped = Stopped {
            acknowledgement_output: output,
            frame_triggers_stopped: triggers,
            outstanding_segments: outstanding,
        };
        let paths: Vec<_> = results.iter().map(|_| clip(1)).collect();
        judge(&events, Some(RUN), &paths)
    };
    use AcknowledgementOutput::{Low, NotOpened, Unknown};
    for results in [&["valid"][..], &[]] {
        assert_eq!(ended(results, Low, Some(true), 0), None);
        is_told(ended(results, Low, Some(false), 0), "without stopping");
        is_told(ended(results, Low, None, 0), "does not know");
        is_told(ended(results, Unknown, Some(true), 0), "state unknown");
        is_told(ended(results, Unknown, None, 0), "does not know");
        let other = AcknowledgementOutput::Other("high".into());
        is_told(ended(results, other, Some(true), 0), "state high");
        is_told(ended(results, Low, Some(true), 1), "1 outstanding");
        is_told(ended(results, NotOpened, Some(false), 0), "without");
    }
    // These sessions opened their cameras, whether they recorded or not.
    for results in [&["valid"][..], &[]] {
        is_told(ended(results, NotOpened, None, 0), "does not know");
        is_told(ended(results, NotOpened, Some(true), 0), "not-opened");
    }
    let unopened = |stopped: Value| {
        let log = Recorder::new().end(stopped).log();
        judge(&events(&log), Some(RUN), &[])
    };
    let not_opened =
        json!({"acknowledgement_output": "not-opened", "frame_triggers_stopped": null});
    assert_eq!(unopened(not_opened), None);
    is_told(unopened(json!({})), "never opened");
}

/// The settings of an event about a recording are those of its acceptance, also
/// if the event itself has others.
#[test]
fn a_running_session_is_judged_like_its_log() {
    let mut session = events(&log_with(&["valid"]));
    let newer = events(&log_with(&["valid"]).replace(
        "\"configuration_revision\":0",
        "\"configuration_revision\":1",
    ));
    for (event, newer) in session.iter_mut().zip(newer) {
        if event.body.segment().is_some() {
            event.body = newer.body;
        }
    }
    let log: String = session.iter().map(|event| event.to_json() + "\n").collect();
    let mut reader = LogReader::new(log.as_bytes());
    reader.by_ref().for_each(drop);
    let SessionEnd::Unknown(reason) = reader.session_end() else {
        panic!("the end has older settings than the recording");
    };
    let (_, errors) = show(RecordStatus::json, |status| {
        show_all(status, &session);
        assert_eq!(
            status.finished(Some(RUN), &[clip(1)]),
            Outcome::RecordingFailed
        );
    });
    assert!(errors.contains(&reason.to_string()), "{errors}");
}

/// The totals and stderr of a session that contradicts itself.
fn totals(events: &[Event]) -> (Value, String) {
    let (output, errors) = show(RecordStatus::json, |status| {
        show_all(status, events);
        assert_eq!(status.finished(Some(RUN), &[]).exit_code(), 1);
    });
    let last = json_lines(&output).pop().unwrap();
    (last["summary"].clone(), errors)
}

/// Nobody knows then which cameras are in the files. It does not matter whether the
/// writer has finished already, but another acquisition is not concerned.
#[test]
fn a_recording_from_other_cameras_than_configured_is_not_proven_valid() {
    let mut recorder = Recorder::new();
    recorder.open();
    let mut places = Vec::new();
    for acquisition in 1..=2 {
        if acquisition == 2 {
            recorder.recover();
        }
        recorder.accept();
        recorder.capture(true);
        recorder.finish(None);
        // Before and after everything about the recording.
        places.push([recorder.place("startup"), recorder.events.len()]);
    }
    let session = recorder.stop().events;
    let hardware = session
        .iter()
        .find(|event| event["event"] == "hardware-configuration");
    for (acquisition, places) in (1..).zip(places) {
        for place in places {
            let mut other = hardware.unwrap().clone();
            other["camera_ids"] = json!(["SYN-LEFT", "SYN-TOP"]);
            other["acquisition_index"] = json!(acquisition);
            let mut session = session.clone();
            session.insert(place, other);
            let (summary, errors) = totals(&events(&common::text(&session)));
            assert_eq!(summary["saved_valid"], 1, "{acquisition} {place}");
            assert_eq!(summary["saved_invalid"], 1);
            for number in 1..=2 {
                let problem = format!("clip-{number:06}.h5: not proven valid");
                assert_eq!(errors.contains(&problem), number == acquisition, "{errors}");
            }
        }
    }
}

/// An event that comes in the wrong acquisition still tells about its own.
#[test]
fn late_hardware_disputes_the_recordings_of_its_own_acquisition() {
    let mut recorder = Recorder::new();
    recorder.open();
    recorder.accept();
    recorder.capture(true);
    recorder.finish(None);
    recorder.recover();
    let other = json!({"acquisition_index": 1, "camera_ids": ["SYN-LEFT", "SYN-TOP"]});
    recorder.emit("hardware-configuration", other);
    recorder.accept();
    let (summary, errors) = totals(&events(&recorder.stop().log()));
    assert_eq!(summary["saved_valid"], 1);
    assert!(
        errors.contains("clip-000001.h5: not proven valid"),
        "{errors}"
    );
    assert!(!errors.contains("clip-000002.h5: "), "{errors}");
}

#[test]
fn settings_that_cannot_apply_prove_no_recording() {
    // In a recovery that needs more frames, or with two sections for one camera.
    let mut early = Recorder::new();
    early.open();
    early.fail();
    early.restart();
    early.emit_startup();
    early.emit_settings([0, 1]);
    let history = early.history();
    early.emit("recovery-history-ready", history.clone());
    early.emit("recovery-complete", history);
    let mut twice = Recorder::new();
    twice.open();
    let place = twice.place("startup");
    twice.events[place]["resolved_configuration"]["camera3"] = json!({"hardware_id": "SYN-LEFT"});
    for mut recorder in [early, twice] {
        recorder.accept();
        let (summary, errors) = totals(&events(&recorder.stop().log()));
        assert_eq!(summary["saved_valid"], 0);
        assert!(
            errors.contains("clip-000001.h5: not proven valid"),
            "{errors}"
        );
    }
}

#[test]
fn a_contradiction_does_not_change_what_happened_to_the_recordings() {
    // The writer never said what became of the first one.
    let session = session_with(&["lost", "valid", "invalid", "incomplete", "not stored"]);
    let counts = |valid, invalid| {
        json!({"accepted": 5, "saved_valid": valid, "saved_invalid": invalid, "incomplete": 1,
            "publication_failures": 2, "rejected": 0})
    };
    let without = |name: &str| {
        let mut events = session.clone();
        events.retain(|event| event.body.name() != name);
        events
    };
    let first_request = session
        .iter()
        .position(|event| event.body.name() == "request")
        .unwrap();
    // The capture was not valid, whatever the writer says.
    let mut praised = session.clone();
    for event in &mut praised {
        if let EventBody::WriterComplete(facts) = &mut event.body {
            facts.validity = Validity::Valid;
        }
    }
    let proven = counts(1, 1);
    // All files are still known, but nothing proves that one is valid.
    let unproven = counts(0, 2);
    for (events, expected) in [
        (without("session-start"), &proven),
        (without("startup"), &unproven),
        (without("frame-loss"), &unproven),
        (without("capture-complete"), &unproven),
        (without("request"), &unproven),
        (session[first_request..].to_vec(), &unproven),
        (praised, &proven),
    ] {
        let (summary, errors) = totals(&events);
        assert_eq!(summary, *expected, "{errors}");
        assert!(
            errors.contains("clip-000005.h5: publication failed"),
            "{errors}"
        );
        let is_named = errors.contains("clip-000002.h5: not proven valid");
        assert_eq!(is_named, expected == &unproven, "{errors}");
        assert!(!errors.contains(" in \n"), "{errors}");
    }
}

/// Only the log is in doubt, so that is what the operator has to look at.
#[test]
fn a_contradiction_names_its_event_and_the_log() {
    let mut events = session_with(&["valid"]);
    events.retain(|event| event.body.name() != "capture-complete");
    let stored = |event: &Event| event.body.name() == "writer-complete";
    let line = events.iter().position(stored).unwrap() + 1;
    let (_, errors) = totals(&events);
    let expected = format!(
        "Recording failed: the session contradicts itself: line {line} of the log does not fit \
         to what the lines before it tell (event writer-complete, {RUN}/runtime.jsonl)\n\
         Not every recording is valid: 1 of 1 in {RUN}\n  \
         clip-000001.h5: not proven valid\n"
    );
    assert_eq!(errors, expected);
}

/// It does not matter whether the evidence comes before or after the file is stored.
#[test]
fn a_recording_is_not_called_valid_if_an_event_speaks_against_it() {
    let session = session_with(&["valid", "valid"]);
    let about = |name: &str, template: &str| adapted(&example(name, template), template, 2);
    let changed = |mut event: Value, key: &str, value: Value| {
        event[key] = value;
        event
    };
    let summary = about("frame-loss", "clip-000001");
    let complete = about("writer-complete", "clip-000001");
    let mut failed = about("acknowledgement", "clip-000001");
    failed["phase"] = json!("low-failed");
    let other_path = changed(complete.clone(), "path", json!(clip(1)));
    let other_acquisition = changed(complete, "capture_acquisition_index", json!(2));
    let captured = about("capture-complete", "clip-000001");
    let queued = about("segment-incomplete-queued", "clip-000003");
    let other_start = changed(about("writer-start", "clip-000001"), "path", json!(clip(1)));
    let last = session.len() - 1;
    let place_of = |name: &str| {
        let mut events = session.iter();
        events.rposition(|event| event.body.name() == name).unwrap()
    };
    let (judged, stored) = (place_of("frame-loss"), place_of("writer-complete"));
    let anywhere = [judged, stored, stored + 1, last];
    const LOG: &str = "not proven valid";
    let cases: [(Value, &str, &[usize]); 15] = [
        // Two requests for one file.
        (about("request", "clip-000001"), LOG, &anywhere),
        (
            about("integrity-fault", "clip-000003"),
            "invalid",
            &anywhere,
        ),
        // The capture was already complete with 200 frames.
        (
            changed(
                captured,
                "frame_counts",
                json!({"SYN-LEFT": 199, "SYN-RIGHT": 199}),
            ),
            "invalid",
            &anywhere,
        ),
        (queued, "invalid", &anywhere),
        (other_start, LOG, &anywhere),
        (other_acquisition, LOG, &anywhere),
        (
            changed(failed.clone(), "failure", json!("stayed high")),
            "invalid",
            &anywhere,
        ),
        (failed, "invalid", &anywhere),
        (about("frame-loss", "clip-000002"), "invalid", &anywhere),
        (
            changed(summary, "losses", json!(["one frame"])),
            "invalid",
            &anywhere,
        ),
        // The first one counts.
        (
            about("writer-complete", "clip-000002"),
            "invalid",
            &[judged, stored],
        ),
        (
            about("writer-complete", "clip-000002"),
            LOG,
            &[stored + 1, last],
        ),
        (other_path, LOG, &anywhere),
        // Before that, they are the result.
        (
            about("writer-failure", "clip-000004"),
            LOG,
            &[stored + 1, last],
        ),
        (
            about("segment-incomplete", "clip-000003"),
            LOG,
            &[stored + 1, last],
        ),
    ];
    for (evidence, word, places) in cases {
        for &place in places {
            let mut events = session.clone();
            events.splice(place..place, common::events(&format!("{evidence}\n")));
            let (summary, errors) = totals(&events);
            let counts = (&summary["saved_valid"], &summary["saved_invalid"]);
            assert_eq!(counts, (&json!(1), &json!(1)), "{place} {evidence}");
            let named = format!("\n  clip-000002.h5: {word}\n");
            assert!(errors.contains(&named), "{place} {evidence}\n{errors}");
        }
    }
}

/// These are the counts of the only `capture-complete`. A second one would be
/// refused whatever it says.
#[test]
fn a_capture_without_all_frames_of_every_camera_is_not_valid() {
    let captured_with = |counts: &[(&str, u64)]| {
        let mut events = session_with(&["valid"]);
        let mut captures = 0;
        for event in &mut events {
            if let EventBody::CaptureComplete(facts) = &mut event.body {
                let counts = counts.iter();
                facts.frame_counts = counts.map(|&(id, count)| (id.into(), count)).collect();
                captures += 1;
            }
        }
        assert_eq!(captures, 1);
        events
    };
    for counts in [
        &[("SYN-LEFT", 0), ("SYN-RIGHT", 0)][..],
        &[("SYN-LEFT", 200), ("SYN-RIGHT", 199)],
        // As many as before each request and after it, but not together.
        &[("SYN-LEFT", 50), ("SYN-RIGHT", 150)],
        &[("SYN-LEFT", 7), ("SYN-RIGHT", 7)],
        &[("SYN-LEFT", 201), ("SYN-RIGHT", 201)],
        &[("SYN-LEFT", 200)],
        &[("SYN-LEFT", 200), ("SYN-TOP", 200)],
        &[("SYN-LEFT", 200), ("SYN-RIGHT", 200), ("SYN-TOP", 200)],
        &[],
    ] {
        let (summary, errors) = totals(&captured_with(counts));
        let saved = (&summary["saved_valid"], &summary["saved_invalid"]);
        assert_eq!(saved, (&json!(0), &json!(1)), "{counts:?}");
        assert!(errors.contains("\n  clip-000001.h5: invalid\n"), "{errors}");
    }
}

/// The number of frames is that of the settings with which it was accepted.
#[test]
fn a_change_of_settings_changes_what_a_whole_capture_is() {
    let captured_with = |frames: u64| {
        let mut recorder = Recorder::new();
        recorder.open();
        recorder.accept();
        recorder.capture(true);
        recorder.apply_settings([20, 30]);
        recorder.accept();
        let mut events = events(&recorder.stop().log());
        let mut captures = events.iter_mut().filter_map(|event| match &mut event.body {
            EventBody::CaptureComplete(facts) => Some(facts),
            _ => None,
        });
        for (capture, frames) in captures.by_ref().zip([200, frames]) {
            for count in capture.frame_counts.values_mut() {
                *count = frames;
            }
        }
        events
    };
    for (frames, outcome) in [(50, Outcome::Ok), (200, Outcome::RecordingFailed)] {
        let (_, errors) = show(RecordStatus::json, |status| {
            show_all(status, &captured_with(frames));
            assert_eq!(status.finished(Some(RUN), &[1, 2].map(clip)), outcome);
        });
        let is_invalid = errors.contains("\n  clip-000002.h5: invalid\n");
        assert_eq!(is_invalid, frames == 200, "{errors}");
        assert!(!errors.contains("clip-000001"), "{errors}");
    }
}

/// Such a file was never announced, so it is not what was accepted.
#[test]
fn a_whole_chain_of_another_acquisition_is_no_proof() {
    let log = log_with(&["valid"]).replace(
        "\"capture_acquisition_index\":1",
        "\"capture_acquisition_index\":2",
    );
    let (summary, errors) = totals(&events(&log));
    assert_eq!(summary["saved_valid"], 0);
    assert!(
        errors.contains("\n  clip-000001.h5: not proven valid\n"),
        "{errors}"
    );
}

/// Without an event that names the path of the recording, no file is known.
#[test]
fn a_recording_at_another_path_is_not_known_to_be_stored() {
    for (result, name) in [
        ("valid", "writer-complete"),
        ("invalid", "writer-complete"),
        ("incomplete", "segment-incomplete"),
    ] {
        let mut lines: Vec<Value> = json_lines(&log_with(&[result]));
        let mut stored = lines.iter_mut().filter(|event| event["event"] == name);
        stored.next().unwrap()["path"] = json!(clip(9));
        assert!(stored.next().is_none());
        let (summary, errors) = totals(&events(&common::text(&lines)));
        assert_eq!(summary["publication_failures"], 1, "{result}");
        assert_eq!(summary["accepted"], 1, "{result}");
        assert!(
            errors.contains("\n  clip-000001.h5: without a known result\n"),
            "{errors}"
        );
    }
}

/// A file that belongs to another acquisition or to other settings is not the
/// recording that was accepted.
#[test]
fn a_recording_of_another_acquisition_is_not_the_accepted_one() {
    let other = NonZeroU64::new(2).unwrap();
    let changes: [fn(&mut SegmentRef, NonZeroU64); 2] = [
        |segment, other| segment.capture_acquisition_index = other,
        |segment, other| segment.configuration_revision = other.get(),
    ];
    for change in changes {
        let mut events = session_with(&["valid"]);
        for event in &mut events {
            if let EventBody::WriterComplete(facts) = &mut event.body {
                change(&mut facts.segment, other);
            }
        }
        let (summary, errors) = totals(&events);
        assert_eq!(summary["saved_valid"], 0);
        assert!(
            errors.contains("\n  clip-000001.h5: not proven valid\n"),
            "{errors}"
        );
    }
}

/// It says nothing about the recordings, which all have their own verdict.
#[test]
fn a_fault_outside_of_a_recording_leaves_its_verdict() {
    let mut events = session_with(&["valid"]);
    let fault = EventBody::IntegrityFault(Box::new(IntegrityFault {
        segment: None,
        fault: Fault {
            reason: "no frame".into(),
            evidence: FaultEvidence::InvalidObservation {},
        },
    }));
    let place = events.len() - 1;
    let fault = Event {
        body: fault,
        ..events[place].clone()
    };
    events.insert(place, fault);
    let (summary, errors) = totals(&events);
    assert_eq!(summary["saved_valid"], 1);
    assert!(!errors.contains("clip-000001.h5: "), "{errors}");
}

/// "Interrupted" says that nothing was recorded.
#[test]
fn a_session_with_recordings_was_not_interrupted_before_it_started() {
    let interrupted = Failure::new(Outcome::Interrupted, "Interrupted", "before startup");
    for (results, expected) in [
        (&[][..], Outcome::Interrupted),
        (&["valid"], Outcome::RecordingFailed),
    ] {
        let (_, errors) = show(RecordStatus::json, |status| {
            show_all(status, &session_with(results));
            assert_eq!(status.failed(&interrupted), expected);
        });
        assert_eq!(
            errors.contains("after it had accepted"),
            !results.is_empty()
        );
    }
}

/// Fails if `work` waits for a reader that never comes, instead of waiting too.
#[cfg(unix)]
fn in_time(work: impl FnOnce() + Send + 'static) {
    let work = std::thread::spawn(work);
    let started = Instant::now();
    while !work.is_finished() {
        assert!(started.elapsed() < Duration::from_secs(60), "it hangs");
        std::thread::sleep(Duration::from_millis(5));
    }
    if let Err(panic) = work.join() {
        std::panic::resume_unwind(panic);
    }
}

/// Shows many events, and returns how long the end took.
#[cfg(unix)]
fn stop_with(output: StatusStream) -> Duration {
    let mut status = RecordStatus::json(output, StatusStream::disabled());
    let session = events(SESSION);
    for _ in 0..50 {
        show_all(&mut status, &session);
    }
    // That is not one session.
    let outcome = status.finished(None, &[]);
    assert_eq!(outcome.exit_code(), 1);
    let started = Instant::now();
    status.close();
    started.elapsed()
}

#[cfg(unix)]
#[test]
fn a_closed_or_full_stdout_does_not_reach_the_recording() {
    in_time(|| {
        let (reader, output) = pipe();
        drop(reader);
        stop_with(output);
        if cfg!(target_os = "linux") {
            let full = File::options().write(true).open("/dev/full").unwrap();
            stop_with(StatusStream::new(full));
        }
        stop_with(StatusStream::disabled());
    });
}

#[cfg(target_os = "linux")]
#[test]
fn a_stalled_client_gets_an_unbroken_beginning_and_delays_the_end_by_a_quarter_second() {
    in_time(|| {
        let (mut reader, output) = pipe();
        // The waiting lines alone must not fit, however fast they are sent.
        rustix::pipe::fcntl_setpipe_size(&reader, 4096).unwrap();
        let elapsed = stop_with(output);
        assert!(elapsed >= Duration::from_millis(250), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");

        // The abandoned writer goes on once somebody reads, and then ends the pipe.
        let mut received = String::new();
        reader.read_to_string(&mut received).unwrap();
        let (complete, _) = show(RecordStatus::json, |status| {
            show_all(status, &events(SESSION));
        });
        let complete = json_lines(&complete);
        let received = json_lines(&received);
        assert!(received.len() >= 64);
        for (line, expected) in received.iter().zip(complete.iter().cycle()) {
            assert_eq!(line["monotonic_ns"], expected["monotonic_ns"]);
        }
    });
}

/// The size of an atomic write, and so of a line, differs between systems. The
/// recorder runs on Linux.
#[cfg(target_os = "linux")]
#[test]
fn a_pipe_gets_every_event_in_one_atomic_write() {
    let (mut reader, output) = pipe();
    let mut status = RecordStatus::json(output, StatusStream::disabled());
    let mut startup = event("startup");
    let EventBody::Startup(facts) = &mut startup.body else {
        unreachable!()
    };
    facts
        .resolved_configuration
        .insert("comment".into(), "é".repeat(4000).into());
    status.event(&startup);
    // A parser refuses a value that is nested as deep as this one.
    let nested = (0..1000).fold(Value::Null, |inner, _| Value::Array(vec![inner]));
    let EventBody::Startup(facts) = &mut startup.body else {
        unreachable!()
    };
    facts.resolved_configuration.insert("nested".into(), nested);
    status.event(&startup);
    let mut written = event("writer-complete");
    let EventBody::WriterComplete(facts) = &mut written.body else {
        unreachable!()
    };
    facts.path = "é".repeat(2000);
    status.event(&written);
    status.close();

    let mut received = String::new();
    reader.read_to_string(&mut received).unwrap();
    assert!(received.lines().all(|line| line.len() < 4096));
    let lines = json_lines(&received);
    assert_eq!(lines[0]["details_omitted"], true);
    assert_eq!(lines[0]["camera_count"], 2);
    assert_eq!(lines[1], lines[0]);
    assert_eq!(lines[2]["valid"], true);
    assert!(
        lines[2]["event_id"]
            .as_str()
            .unwrap()
            .ends_with("clip-000001.h5")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_long_failure_label_keeps_the_reason() {
    let (mut reader, output) = pipe();
    let mut status = RecordStatus::json(output, StatusStream::disabled());
    let label = format!("Cannot open /{}", "é/".repeat(900));
    let failure = Failure::new(Outcome::ResourcesUnavailable, label, "disk full");
    status.failed(&failure);
    status.close();

    let mut received = String::new();
    reader.read_to_string(&mut received).unwrap();
    let line = &json_lines(&received)[0];
    assert_eq!(line["details_omitted"], true);
    assert_eq!(line["code"], "resources_unavailable");
    let message = line["message"].as_str().unwrap();
    assert!(message.starts_with("Cannot open /é/"), "{message}");
    assert!(message.ends_with(": disk full"), "{message}");
}

#[test]
fn what_the_camera_program_prints_stays_out_of_the_event_stream() {
    let printed = "NOTICE\tboard 0\n{\"event\":\"finished\"}\n";
    for status in [RecordStatus::json, text_status] {
        let (output, errors) = show(status, |status| {
            status.camera_output(printed, true);
            show_all(status, &session_with(&[]));
            status.finished(Some(RUN), &[]);
        });
        assert_eq!(
            output.matches("finished").count(),
            usize::from(output.starts_with('{'))
        );
        assert!(!output.contains("NOTICE"));
        assert_eq!(errors, "Camera program: {\"event\":\"finished\"}\n");
    }
}

#[test]
fn wrong_arguments_of_a_recording_are_a_final_event() {
    let failure = Failure {
        outcome: Outcome::UsageError,
        label: "--config is missing".into(),
        reason: None,
        diagnostic: None,
    };
    let is_incomplete = |told| {
        let line = usage_error_event(&failure, told);
        json_lines(&line)[0]["stderr_incomplete"].clone()
    };
    assert_eq!(is_incomplete(false), true);
    assert_eq!(is_incomplete(true), Value::Null);
    let line = usage_error_event(&failure, true);
    assert!(line.ends_with("}\n") && line.lines().count() == 1);
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap(),
        json!({
            "event": "error", "event_version": 2, "command_version": 1, "code": "usage_error",
            "severity": "error", "exit_code": 2, "message": "--config is missing",
            "error": {"message": "--config is missing"},
        })
    );
}

/// Calls the camera library's output as often as `lines` says, and then fails.
#[cfg(target_os = "linux")]
fn fail_after(status: &mut RecordStatus, lines: usize) {
    for number in 1..=lines {
        // Together they do not fit into a pipe.
        status.camera_output(&format!("line {number} {}", "x".repeat(100)), true);
    }
    let failure = Failure::new(Outcome::AcquisitionFailed, "Recording failed", "no cameras");
    status.failed(&failure);
}

/// Checks that every line is there or counted, and that the failure is last.
#[cfg(target_os = "linux")]
fn account_for(errors: &str, lines: usize) -> usize {
    let mut next = 1;
    let mut left_out = 0;
    let (last, earlier) = errors
        .lines()
        .rev()
        .collect::<Vec<_>>()
        .split_first()
        .map_or(("", Vec::new()), |(last, earlier)| {
            (*last, earlier.iter().rev().copied().collect())
        });
    assert_eq!(last, "Recording failed: no cameras", "{errors}");
    for line in earlier {
        if let Some(number) = line.strip_prefix("Camera program: line ") {
            let (number, _) = number.split_once(' ').unwrap();
            assert_eq!(number.parse(), Ok(next));
            next += 1;
        } else {
            let count = line.strip_prefix('(').unwrap().split(' ').next().unwrap();
            let count: usize = count.parse().unwrap();
            left_out += count;
            next += count;
        }
    }
    assert_eq!(next, lines + 1);
    left_out
}

#[cfg(target_os = "linux")]
#[test]
fn camera_lines_never_push_out_the_failure() {
    in_time(|| {
        const LINES: usize = 5000;
        // Every reader is fast enough for a file.
        let (_, errors) = show(text_status, |status| fail_after(status, LINES));
        account_for(&errors, LINES);
        let (_, errors) = show(text_status, |status| fail_after(status, 100));
        assert_eq!(account_for(&errors, 100), 0);

        // This one begins late.
        let (mut reader, errors) = pipe();
        let mut status = text_status(StatusStream::disabled(), errors);
        fail_after(&mut status, LINES);
        let started = Instant::now();
        status.close();
        assert!(started.elapsed() < Duration::from_secs(5));
        let mut received = String::new();
        reader.read_to_string(&mut received).unwrap();
        assert!(account_for(&received, LINES) > 0);
    });
}

/// The time for the end is not used up by lines that nothing depends on.
#[cfg(target_os = "linux")]
#[test]
fn a_slow_reader_gets_the_failure_instead_of_every_camera_line() {
    in_time(|| {
        const LINES: usize = 900;
        let (mut reader, errors) = pipe();
        rustix::pipe::fcntl_setpipe_size(&reader, 4096).unwrap();
        let received = std::thread::spawn(move || {
            let mut received = Vec::new();
            let mut buffer = [0; 64];
            while let Ok(read @ 1..) = reader.read(&mut buffer) {
                received.extend(&buffer[..read]);
                std::thread::sleep(Duration::from_millis(1));
            }
            String::from_utf8(received).unwrap()
        });
        let mut status = text_status(StatusStream::disabled(), errors);
        fail_after(&mut status, LINES);
        status.close();
        // The process would end now, so nothing that comes later counts.
        let written = Instant::now();
        let left_out = account_for(&received.join().unwrap(), LINES);
        assert!(left_out > 0 && left_out < LINES);
        assert!(written.elapsed() < Duration::from_millis(500));
    });
}

/// `2>&1` with a reader that begins late.
#[cfg(target_os = "linux")]
#[test]
fn camera_lines_leave_room_for_the_events_in_a_common_pipe() {
    in_time(|| {
        let (mut reader, writer) = io::pipe().unwrap();
        let [output, errors] = [writer.try_clone().unwrap(), writer]
            .map(|end| StatusStream::new(File::from(std::os::fd::OwnedFd::from(end))));
        let mut status = RecordStatus::json(output, errors);
        for number in 0..5000 {
            status.camera_output(&format!("line {number} {}", "x".repeat(100)), true);
        }
        // Longer than the first line without room waits.
        std::thread::sleep(Duration::from_millis(300));
        let shown = ["startup", "writer-complete", "shutdown-complete"];
        for name in shown {
            status.event(&event(name));
        }
        fail_after(&mut status, 0);
        status.close();
        let mut received = String::new();
        reader.read_to_string(&mut received).unwrap();
        for name in shown.iter().chain(&["error"]) {
            let start = format!("{{\"event\":\"{name}\"");
            assert!(
                received.lines().any(|line| line.starts_with(&start)),
                "{name}"
            );
        }
        assert!(received.contains("\nRecording failed: no cameras\n"));
    });
}

#[test]
fn a_line_of_any_length_neither_delays_the_recording_nor_hides_the_failure() {
    let long = "\u{1b}".repeat(40_000_000);
    let (_, errors) = show(text_status, |status| {
        let started = std::time::Instant::now();
        status.camera_output(&long, true);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        let failure = Failure::new(Outcome::AcquisitionFailed, "Recording failed", "no cameras");
        status.failed(&failure);
    });
    assert!(errors.len() < 10_000);
    assert!(errors.ends_with("(39999000 more bytes)\nRecording failed: no cameras\n"));

    let failure = Failure::new(Outcome::RecordingFailed, "Recording failed", long);
    // A pipe would limit the length of an event.
    let file = tempfile::NamedTempFile::new().unwrap();
    let to_file = StatusStream::new(file.reopen().unwrap());
    let to_file = |_, errors| RecordStatus::json(to_file, errors);
    let (_, errors) = show(to_file, |status| {
        status.failed(&failure);
    });
    // If the disk is slow, another line says so, and the file grows later.
    let told = errors.lines().next().unwrap();
    assert!(told.starts_with("Recording failed: \\u{1b}"));
    assert!(told.ends_with("(39990000 more bytes)"));
    let started = std::time::Instant::now();
    let output = loop {
        let output = std::fs::read_to_string(file.path()).unwrap_or_default();
        if output.ends_with('\n') {
            break output;
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(60));
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    let message = &json_lines(&output)[0]["message"];
    assert!(message.as_str().unwrap().ends_with("(39990000 more bytes)"));
}

#[test]
fn stderr_names_the_recordings_that_are_not_valid() {
    let account = |events: &[Event], paths: &[String]| {
        let shown = [RecordStatus::json, text_status].map(|status| {
            // These are more events at once than stdout has room for.
            let status = |_, errors| status(StatusStream::disabled(), errors);
            let session = |status: &mut RecordStatus| {
                show_all(status, events);
                status.finished(Some(RUN), paths);
            };
            show(status, session).1
        });
        assert_eq!(shown[0], shown[1]);
        shown[0].clone()
    };
    assert_eq!(
        account(&session_with(&["valid"; 5]), &[1, 2, 3, 4, 5].map(clip)),
        ""
    );

    // However many there are, the text stays short.
    let mut results = vec!["incomplete"; 13];
    results[0] = "valid";
    let errors = account(&session_with(&results), &[clip(1)]);
    let lines: Vec<_> = errors.lines().collect();
    assert_eq!(lines.len(), 12);
    assert_eq!(
        lines[0],
        format!("Not every recording is valid: 12 of 13 in {RUN}")
    );
    assert_eq!(lines[1], "  clip-000002.h5: incomplete");
    assert_eq!(lines[11], "  and 2 more");

    // A name cannot control the terminal or fill the output.
    let name = format!("a\n\u{1b}[2J{}", "x".repeat(100_000));
    let escaped = json!(name).to_string();
    let session = log_with(&["not stored"]).replace("clip-000001", escaped.trim_matches('"'));
    let errors = account(&events(&session), &[]);
    assert_eq!(errors.lines().count(), 2, "{errors}");
    assert!(errors.contains("\n  a\\n\\u{1b}[2Jxxx") && errors.len() < 20_000);
}

/// Without a reader of stdout, only stderr can tell.
#[cfg(target_os = "linux")]
#[test]
fn stderr_says_that_output_was_lost() {
    let account = |output: StatusStream| {
        let (errors, to_errors) = read_stream();
        let mut status = RecordStatus::json(output, to_errors);
        // Not more events than can wait.
        show_all(&mut status, &session_with(&["valid"; 10]));
        let paths: Vec<_> = (1..=10).map(clip).collect();
        assert_eq!(status.finished(Some(RUN), &paths), Outcome::Ok);
        status.close();
        errors.join().unwrap()
    };
    in_time(move || {
        let (reader, output) = pipe();
        drop(reader);
        let errors = account(output);
        assert!(
            errors.starts_with("The output is not complete, "),
            "{errors}"
        );
        assert!(
            errors.contains(" messages are missing: Broken pipe"),
            "{errors}"
        );
        assert_eq!(errors.lines().count(), 1);

        let full = File::options().write(true).open("/dev/full").unwrap();
        assert!(account(StatusStream::new(full)).contains(": No space left on device"));

        let (stalled, output) = pipe();
        rustix::pipe::fcntl_setpipe_size(&stalled, 4096).unwrap();
        let errors = account(output);
        assert!(
            errors.contains("the reader did not take the rest in time"),
            "{errors}"
        );

        let errors = account(cam_recorder_events::StatusTarget::stalled().start());
        let expected = "The output is not complete, nothing was shown: it does not answer\n";
        assert_eq!(errors, expected);

        // Nobody expects these.
        assert_eq!(account(StatusStream::disabled()), "");
        assert_eq!(account(read_stream().1), "");
    });
}

/// Without a reader of stderr, only stdout can tell.
#[cfg(target_os = "linux")]
#[test]
fn the_last_event_says_that_stderr_was_lost() {
    let last = |errors: StatusStream, result: &str| {
        let (text, output) = read_stream();
        let mut status = RecordStatus::json(output, errors);
        show_all(&mut status, &session_with(&[result]));
        status.finished(Some(RUN), &[clip(1)]);
        status.close();
        let last = json_lines(&text.join().unwrap()).pop().unwrap();
        assert_eq!(last["event"], "finished");
        last["stderr_incomplete"].clone()
    };
    in_time(move || {
        let full = || File::options().write(true).open("/dev/full").unwrap();
        let (reader, closed) = pipe();
        drop(reader);
        // A pipe that is full before the session writes to it.
        let (stalled, mut writer) = io::pipe().unwrap();
        let size = rustix::pipe::fcntl_setpipe_size(&stalled, 4096).unwrap();
        writer.write_all(&vec![b'z'; size]).unwrap();
        let waiting = StatusStream::new(File::from(std::os::fd::OwnedFd::from(writer)));
        let silent = cam_recorder_events::StatusTarget::stalled().start();
        for errors in [StatusStream::new(full()), closed, waiting, silent] {
            assert_eq!(last(errors, "invalid"), true);
        }
        // A long event is shortened for a pipe, but not by this.
        let (mut reader, output) = pipe();
        let mut status = RecordStatus::json(output, StatusStream::new(full()));
        let reason = "no cameras ".repeat(900);
        status.failed(&Failure::new(
            Outcome::AcquisitionFailed,
            "Recording failed",
            &*reason,
        ));
        status.close();
        let mut text = String::new();
        reader.read_to_string(&mut text).unwrap();
        let error = json_lines(&text).pop().unwrap();
        assert_eq!(error["details_omitted"], true);
        assert_eq!(error["stderr_incomplete"], true);

        // Only lines of the camera library are missing.
        let (text, output) = read_stream();
        let mut status = RecordStatus::json(output, StatusStream::new(full()));
        status.camera_output("board 0 opened\n", true);
        show_all(&mut status, &session_with(&["valid"]));
        status.finished(Some(RUN), &[clip(1)]);
        status.close();
        let finished = json_lines(&text.join().unwrap()).pop().unwrap();
        assert_eq!(finished["event"], "finished");
        assert_eq!(finished["stderr_incomplete"], Value::Null);

        // Nothing is missing if there was nothing to say, or nobody to hear it.
        assert_eq!(last(StatusStream::new(full()), "valid"), Value::Null);
        assert_eq!(last(StatusStream::disabled(), "invalid"), Value::Null);
        assert_eq!(last(read_stream().1, "invalid"), Value::Null);
    });
}

/// Another process that shares the output can make it non-blocking.
#[cfg(target_os = "linux")]
#[test]
fn a_report_waits_for_a_reader_of_a_non_blocking_pipe() {
    let (mut reader, writer) = io::pipe().unwrap();
    rustix::pipe::fcntl_setpipe_size(&writer, 4096).unwrap();
    rustix::fs::fcntl_setfl(&writer, rustix::fs::OFlags::NONBLOCK).unwrap();
    let report = "0123456789abcde\n".repeat(2000);
    let received = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        let mut received = String::new();
        reader.read_to_string(&mut received).map(|_| received)
    });
    let mut errors = Vec::new();
    // Buffered by lines, like stdout.
    let mut output = io::LineWriter::new(writer);
    let code = deliver_report(Outcome::Ok, report.as_bytes(), &mut output, &mut errors);
    drop(output);
    assert_eq!((code, errors), (0, Vec::new()));
    assert!(received.join().unwrap().unwrap() == report);
}
