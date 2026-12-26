mod common;

use cam_recorder_events::{
    ColorChoice, Diagnostic, Event, EventBody, EventRenderer, Failure, Outcome, RecordStatus,
    RecordingSummary, StatusStream, Style, deliver_failure, deliver_report, usage_error_event,
};
use common::{SESSION, event, events};
use serde_json::{Value, json};
#[cfg(unix)]
use std::time::{Duration, Instant};
use std::{
    fs::File,
    io::{self, Read, Seek, Write},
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

/// Shows a session on regular files and returns stdout and stderr.
fn show(
    status: impl FnOnce(StatusStream, StatusStream) -> RecordStatus,
    session: impl FnOnce(&mut RecordStatus),
) -> (String, String) {
    let files = [(); 2].map(|()| tempfile::tempfile().unwrap());
    let [output, errors] = files
        .each_ref()
        .map(|file| StatusStream::new(file.try_clone().unwrap()));
    let mut status = status(output, errors);
    session(&mut status);
    status.close();
    let [output, errors] = files.map(|mut file: File| {
        let mut text = String::new();
        file.rewind().unwrap();
        file.read_to_string(&mut text).unwrap();
        text
    });
    (output, errors)
}

fn stopped_with(summary: RecordingSummary) -> Event {
    let mut stopped = event("shutdown-complete");
    let EventBody::ShutdownComplete(facts) = &mut stopped.body else {
        unreachable!()
    };
    facts.summary = summary;
    stopped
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
    let summary = RecordingSummary {
        saved_valid: 1,
        saved_invalid: 1,
        rejected: 2,
        ..Default::default()
    };
    let paths = ["/data/run/a.h5".to_owned(), "/data/run/b.h5".to_owned()];
    let (output, errors) = show(RecordStatus::json, |status| {
        for event in events(SESSION) {
            status.event(&event);
        }
        status.event(&stopped_with(summary));
        let outcome = status.finished(Some("/data/run"), &paths);
        assert_eq!(outcome, Outcome::CaptureInvalid);
    });
    let verdict = "Not every recording is valid: 1 invalid, 0 incomplete\n";
    assert_eq!(errors, verdict);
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
        "failure",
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
            "code": "capture_invalid", "severity": "error", "exit_code": 1,
            "run_directory": "/data/run", "artifact_paths": paths,
            "summary": {"accepted": 2, "saved_valid": 1, "saved_invalid": 1, "incomplete": 0,
                "publication_failures": 0, "rejected": 2},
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
    let session = |status: &mut RecordStatus| {
        status.event(&event("shutdown-complete"));
        assert_eq!(status.failed(&failure), Outcome::PublicationFailed);
    };
    let (output, errors) = show(RecordStatus::json, session);
    assert_eq!(errors, "Recording failed: disk full\n");
    let last = &json_lines(&output)[1];
    assert_eq!(last["event"], "error");
    assert_eq!(last["code"], "publication_failed");
    assert_eq!(last["message"], "Recording failed: disk full");
    assert_eq!(last["summary"]["accepted"], 4);

    let (output, errors) = show(text_status, session);
    assert_eq!(errors, "Recording failed: disk full\n");
    assert_eq!(
        output,
        "Session stopped  4 accepted, 1 saved valid, 1 saved invalid, 1 incomplete, \
         1 publication failures, 2 rejected\n"
    );

    let (output, _) = show(RecordStatus::json, |status| {
        status.failed(&failure);
    });
    assert_eq!(json_lines(&output)[0].get("summary"), None);
}

#[test]
fn an_operator_can_follow_a_session() {
    let (output, _) = show(text_status, |status| {
        for event in events(SESSION) {
            status.event(&event);
        }
        status.event(&stopped_with(RecordingSummary::default()));
        status.finished(None, &[]);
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
        "Waiting to reopen cameras  cameras are not available\n",
        "Camera acquisition recovered\n",
        "clip-000004.h5\nRecording Capacity  1/2 in flight  /  1 slot free\n",
        "Cleanup failed  keyboard-terminal-restore: the terminal is gone\n",
    ] {
        assert!(output.contains(line), "{line}{output}");
    }
    assert!(output.ends_with("0 rejected\nNo run directory retained.\n"));
}

/// The totals of the outcome are those that the session log has.
#[test]
fn a_session_without_its_totals_has_failed() {
    for status in [RecordStatus::json, text_status] {
        let (output, errors) = show(status, |status| {
            status.event(&event("startup"));
            let outcome = status.finished(Some("/data/run"), &["/data/run/a.h5".into()]);
            assert_eq!(outcome, Outcome::RecordingFailed);
        });
        assert_eq!(
            errors,
            "Recording failed: the session ended without its totals\n"
        );
        assert!(!output.contains("finished"));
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
        for event in &session {
            status.event(event);
        }
    }
    let outcome = status.finished(None, &[]);
    assert_eq!(outcome, Outcome::PublicationFailed);
    let started = Instant::now();
    status.close();
    started.elapsed()
}

/// The size of an atomic write, and so of a line, differs between systems. The
/// recorder runs on Linux.
#[cfg(unix)]
fn pipe() -> (io::PipeReader, StatusStream) {
    let (reader, writer) = io::pipe().unwrap();
    let writer = File::from(std::os::fd::OwnedFd::from(writer));
    (reader, StatusStream::new(writer))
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
            for event in events(SESSION) {
                status.event(&event);
            }
        });
        let complete = json_lines(&complete);
        let received = json_lines(&received);
        assert!(received.len() >= 64);
        for (line, expected) in received.iter().zip(complete.iter().cycle()) {
            assert_eq!(line["monotonic_ns"], expected["monotonic_ns"]);
        }
    });
}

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
            status.camera_output(printed);
            status.event(&stopped_with(RecordingSummary::default()));
            status.finished(Some("/data/run"), &[]);
        });
        assert!(output.lines().count() <= 2);
        assert!(!output.contains("NOTICE"));
        assert_eq!(
            errors,
            "Camera program: NOTICE\\tboard 0\nCamera program: {\"event\":\"finished\"}\n"
        );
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
    let line = usage_error_event(&failure);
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
        status.camera_output(&format!("line {number} {}", "x".repeat(100)));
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
            status.camera_output(&format!("line {number} {}", "x".repeat(100)));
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
        status.camera_output(&long);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        let failure = Failure::new(Outcome::AcquisitionFailed, "Recording failed", "no cameras");
        status.failed(&failure);
    });
    assert!(errors.len() < 10_000);
    assert!(errors.ends_with("(39999000 more bytes)\nRecording failed: no cameras\n"));

    let failure = Failure::new(Outcome::RecordingFailed, "Recording failed", long);
    let (output, errors) = show(RecordStatus::json, |status| {
        status.failed(&failure);
    });
    assert!(errors.starts_with("Recording failed: \\u{1b}"));
    assert!(errors.ends_with("(39990000 more bytes)\n"));
    let message = &json_lines(&output)[0]["message"];
    assert!(message.as_str().unwrap().ends_with("(39990000 more bytes)"));
}

#[test]
fn stderr_names_what_is_wrong_with_a_session_that_stopped() {
    let summary = |saved_invalid, incomplete, publication_failures| RecordingSummary {
        saved_valid: 5,
        saved_invalid,
        incomplete,
        publication_failures,
        ..Default::default()
    };
    for (summary, expected) in [
        (summary(0, 0, 0), ""),
        (
            summary(0, 2, 0),
            "Not every recording is valid: 0 invalid, 2 incomplete\n",
        ),
        (
            summary(1, 0, 3),
            "Not every recording is valid: 3 not stored, 1 invalid, 0 incomplete\n",
        ),
    ] {
        for status in [RecordStatus::json, text_status] {
            let (_, errors) = show(status, |status| {
                status.event(&stopped_with(summary));
                status.finished(Some("/data/run"), &[]);
            });
            assert_eq!(errors, expected);
        }
    }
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
