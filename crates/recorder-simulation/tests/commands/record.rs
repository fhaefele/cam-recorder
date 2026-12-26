//! `record` and readers that are slow, gone or never there.

use super::*;
use std::os::unix::process::ExitStatusExt;

#[test]
fn a_recording_is_the_same_whoever_reads_its_output() {
    const SCENARIO: &str = "segments=30 last-invalid";
    let read = Session::new();
    let arguments = ["record", "--config", &read.config, "--json"];
    let output = run(SCENARIO, &arguments);
    assert_eq!(output.status.code(), Some(1));
    let expected = read.recorded();
    assert_eq!(expected.0.len(), 30);
    assert_eq!(expected.2.saved_invalid, 1);

    type Stream = fn() -> Stdio;
    let streams: [(&str, Stream, Stream); 4] = [
        ("stdout closed", closed_pipe, Stdio::null),
        ("both closed", closed_pipe, closed_pipe),
        ("disk full", full_disk, full_disk),
        ("nothing", Stdio::null, Stdio::null),
    ];
    for (name, stdout, stderr) in streams {
        for form in [&["--json"][..], &[], &["-v"]] {
            let session = Session::new();
            let mut command = command(SCENARIO, &["record", "--config", &session.config]);
            let status = command.args(form).stdout(stdout()).stderr(stderr());
            assert_eq!(status.status().unwrap().code(), Some(1), "{name} {form:?}");
            assert_eq!(session.recorded(), expected, "{name} {form:?}");
        }
    }
}

#[test]
fn a_recording_does_not_notice_that_its_output_is_closed_from_the_start() {
    let session = Session::new();
    let status = Command::new("sh")
        .args(["-c", r#"exec "$0" record --config "$1" --json >&- 2>&-"#])
        .args([PROGRAM, &session.config])
        .env("SIMULATION", "segments=3")
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(0));
    assert_eq!(session.recorded().0.len(), 3);
}

#[test]
fn a_reader_that_stops_reading_neither_blocks_the_recording_nor_gets_a_hole() {
    const SEGMENTS: usize = 400;
    let session = Session::new();
    let (mut output, stdout) = pipe().unwrap();
    let (errors, stderr) = pipe().unwrap();
    let scenario = format!("segments={SEGMENTS}");
    // The end of the process is the proof. Both pipes are read only afterwards.
    let status = command(
        &scenario,
        &["record", "--config", &session.config, "--json"],
    )
    .stdout(stdout)
    .stderr(stderr)
    .status()
    .unwrap();
    assert_eq!(status.code(), Some(0));
    drop(errors);
    let (recordings, _, summary) = session.recorded();
    assert_eq!(recordings.len(), SEGMENTS);
    assert_eq!(summary.saved_valid, SEGMENTS as u64);

    let mut received = Vec::new();
    output.read_to_end(&mut received).unwrap();
    assert!(
        received
            .split(|&byte| byte == b'\n')
            .all(|line| line.len() < PIPE_BUF)
    );
    let received = lines(&received);
    let log = fs::read(session.run_directory().join("runtime.jsonl")).unwrap();
    let logged = lines(&log);
    let streamed = |event: &&Value| {
        let hidden = ["capture-complete", "writer-start"];
        !hidden.iter().any(|name| event["event"] == *name)
            && !(event["event"] == "frame-loss" && event["valid"] == true)
    };
    let expected: Vec<_> = logged.iter().filter(streamed).collect();
    assert!(received.len() > 50 && received.len() < expected.len());
    for (line, expected) in received.iter().zip(expected) {
        // A line of a pipe can be shortened, so only its identity is compared.
        for key in ["event", "monotonic_ns", "event_id"] {
            assert_eq!(line[key], expected[key]);
        }
    }
}

#[test]
fn a_stalled_stderr_holds_up_nothing() {
    for (scenario, code) in [
        ("segments=50 camera-lines=3000", 0),
        ("segments=50 camera-lines=3000 cameras-lost", 1),
        ("segments=50 worker-panics=100", 0),
        ("segments=50 panics", 1),
    ] {
        let session = Session::new();
        let (_reader, stderr) = full_pipe();
        let output = command(scenario, &["record", "--config", &session.config, "--json"])
            .stderr(stderr)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code), "{scenario}");
        let (recordings, _, summary) = session.recorded();
        assert_eq!((recordings.len(), summary.saved_valid), (50, 50));
        assert_eq!(lines(&output.stdout).pop().unwrap()["exit_code"], code);
    }
}

/// The output of a service can be read when the recorder is long gone. What the
/// camera library prints would fill the pipe several times.
#[test]
fn the_verdict_waits_in_the_pipe_for_a_reader_who_comes_after_the_end() {
    let session = Session::new();
    let (mut reader, writer) = pipe().unwrap();
    let scenario = "segments=3 camera-lines=3000 cameras-lost";
    let child = start(scenario, &session)
        .stdout(writer.try_clone().unwrap())
        .stderr(writer)
        .spawn()
        .unwrap();
    assert_eq!(end_of(child).code(), Some(1));
    let mut received = String::new();
    reader.read_to_string(&mut received).unwrap();
    let reason = "Recording failed: the cameras did not come back";
    assert!(received.contains(&format!("\n{reason}\n")));
    assert!(received.contains(" lines left out here)\n"));
    let events = received.lines().filter(|line| line.starts_with('{'));
    let events: Vec<Value> = events
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let last = events.last().unwrap();
    assert_eq!(
        (&last["event"], &last["message"]),
        (&json!("error"), &json!(reason))
    );
    let writes = events
        .iter()
        .filter(|event| event["event"] == "writer-complete");
    assert_eq!(writes.count(), 3);
}

#[test]
fn a_panic_is_a_failure_with_a_reason() {
    let session = Session::new();
    let arguments = ["record", "--config", &session.config, "--json"];
    let output = run("segments=2 panics", &arguments);
    assert_eq!(output.status.code(), Some(1));
    let last = lines(&output.stdout).pop().unwrap();
    assert_eq!(last["event"], "error");
    assert_eq!(last["code"], "recording_failed");
    assert_eq!(last["summary"]["saved_valid"], 2);
    let message = "Recording failed: internal error: a synthetic fault";
    assert_eq!(last["message"], message);
    let errors = text(&output.stderr);
    let mut errors = errors.lines().rev();
    assert_eq!(errors.next(), Some(message));
    let report = errors.next().unwrap();
    assert!(
        report.starts_with("Internal error in thread main at crates/"),
        "{report}"
    );
    assert!(report.ends_with(": a synthetic fault"));

    // The session goes on if it does not depend on the thread.
    let output = run("worker-panics=12", &arguments);
    assert_eq!(output.status.code(), Some(0));
    let errors = text(&output.stderr);
    let report = "Internal error in thread worker at ";
    assert_eq!(errors.matches(report).count(), 10);
    assert!(errors.contains(": a synthetic\\n\\u{1b}[2Jfault\n"));
    assert!(errors.ends_with("(2 lines left out here)\n"));
}

/// The line still waits behind those of the camera library, for which the pipe
/// has no more room, when the process ends.
#[test]
fn a_panic_that_ends_the_process_is_still_reported() {
    let session = Session::new();
    let (mut reader, stderr) = pipe().unwrap();
    let child = start("camera-lines=300 aborts", &session)
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .unwrap();
    assert_eq!(end_of(child).signal(), Some(Signal::ABORT.as_raw()));
    let mut errors = String::new();
    reader.read_to_string(&mut errors).unwrap();
    let report = ": a synthetic fault in a callback\n";
    assert_eq!(errors.matches(report).count(), 1, "{errors}");
}

/// The file is on a disk that does not answer.
#[test]
fn a_command_that_waits_for_its_session_file_can_be_ended() {
    const LIBRARY: &str = r#"
        #include <string.h>
        #include <unistd.h>
        int open64(const char *path, int flags, ...) {
            const char *name = strrchr(path, '/');
            if (name && !strcmp(name, "/session.toml")) {
                write(1, "waiting", 7);
                for (;;) pause();
            }
            return openat(-100, path, flags, 0666);
        }
    "#;
    let session = Session::new();
    let source = session.directory.path().join("stalled.c");
    let library = source.with_extension("so");
    let declared = "int openat(int, const char *, int, ...);";
    fs::write(&source, format!("{declared}{LIBRARY}")).unwrap();
    // Rust needs the same program to link this test.
    let built = Command::new("cc")
        .args(["-shared", "-fPIC", "-w", "-o"])
        .args([&library, &source])
        .status();
    assert!(built.unwrap().success());
    for end in [Signal::INT, Signal::TERM] {
        let (mut reader, stdout) = pipe().unwrap();
        let child = start("", &session)
            .env("LD_PRELOAD", &library)
            .stdout(stdout)
            .spawn()
            .unwrap();
        reader.read_exact(&mut [0; 7]).unwrap();
        signal(&child, end);
        assert_eq!(end_of(child).signal(), Some(end.as_raw()));
        assert!(!session.directory.path().join("recordings").exists());
    }
}

#[test]
fn a_session_without_its_totals_is_no_success() {
    let session = Session::new();
    let arguments = ["record", "--config", &session.config, "--json"];
    let output = run("no-totals", &arguments);
    assert_eq!(output.status.code(), Some(1));
    let last = lines(&output.stdout).pop().unwrap();
    assert_eq!(last["code"], "recording_failed");
}

#[test]
fn a_reader_that_is_a_little_late_still_gets_the_verdict() {
    let session = Session::new();
    let (mut reader, stdout) = full_pipe();
    let child = start("segments=3", &session)
        .stdout(stdout)
        .spawn()
        .unwrap();
    wait_for(&session, "shutdown-complete");
    thread::sleep(Duration::from_millis(100));
    let mut received = Vec::new();
    reader.read_to_end(&mut received).unwrap();
    assert_eq!(end_of(child).code(), Some(0));
    let last = lines(&received[PIPE_BUF..]).pop().unwrap();
    assert_eq!(last["event"], "finished");
}

#[test]
fn a_stop_that_is_asked_for_again_does_not_cut_off_the_end() {
    for repeated in [Signal::INT, Signal::TERM, Signal::HUP] {
        let session = Session::new();
        let (_stalled, stdout) = full_pipe();
        let scenario = "segments=3 last-invalid until-stop";
        let child = start(scenario, &session).stdout(stdout).spawn().unwrap();
        wait_for(&session, "startup");
        signal(&child, Signal::INT);
        wait_for(&session, "shutdown-complete");
        // The program now waits for its reader for a quarter of a second.
        thread::sleep(Duration::from_millis(50));
        signal(&child, repeated);
        assert_eq!(end_of(child).code(), Some(1), "{repeated:?}");
        assert_eq!(session.recorded().0.len(), 3);
    }
}

/// A parent process can leave signals blocked. A crash in a thread for which
/// that is still so would not restore the terminal.
#[test]
fn every_thread_starts_after_the_signals_are_set_up() {
    let session = Session::new();
    let mut command = Command::new("env");
    let child = command
        .args(["--block-signal=SEGV", PROGRAM, "record", "--config"])
        .arg(&session.config)
        .env("SIMULATION", "until-stop")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    wait_for(&session, "startup");
    let threads = fs::read_dir(format!("/proc/{}/task", child.id())).unwrap();
    let mut names = Vec::new();
    for thread in threads {
        let status = fs::read_to_string(thread.unwrap().path().join("status")).unwrap();
        let field = |name| {
            let mut lines = status.lines();
            lines
                .find_map(|line| line.strip_prefix(name))
                .unwrap()
                .trim()
        };
        let blocked = u64::from_str_radix(field("SigBlk:"), 16).unwrap();
        let segv = 1 << (Signal::SEGV.as_raw() - 1);
        assert_eq!(blocked & segv, 0, "{}", field("Name:"));
        names.push(field("Name:").to_owned());
    }
    signal(&child, Signal::TERM);
    assert_eq!(end_of(child).code(), Some(0));
    assert_eq!(
        names.iter().filter(|name| *name == "status-output").count(),
        2
    );
}

#[test]
fn a_client_gets_events_only_and_the_verdict_last() {
    let session = Session::new();
    let arguments = ["record", "--config", &session.config, "--json"];
    let output = run("segments=2 last-invalid", &arguments);
    assert_eq!(output.status.code(), Some(1));
    let events = lines(&output.stdout);
    let (last, earlier) = events.split_last().unwrap();
    assert!(earlier.iter().all(|event| event["event"] != "finished"));
    let run_directory = session.run_directory().canonicalize().unwrap();
    let clip = |number| run_directory.join(format!("clip-000{number}.h5"));
    assert_eq!(
        *last,
        json!({"event": "finished", "event_version": 2, "command_version": 1,
            "code": "capture_invalid", "severity": "error", "exit_code": 1,
            "run_directory": run_directory, "artifact_paths": [clip(1), clip(2)],
            "summary": {"accepted": 2, "saved_valid": 1, "saved_invalid": 1, "incomplete": 0,
                "publication_failures": 0, "rejected": 0}})
    );
    // Whoever has lost the events still learns why the exit code is not 0.
    let account = format!(
        "Not every recording is valid: 1 of 2 in {}\n  clip-0002.h5: invalid\n",
        run_directory.display()
    );
    assert!(text(&output.stderr).ends_with(&account));
}

#[test]
fn a_run_without_a_directory_says_so() {
    let session = Session::new();
    let arguments = ["record", "--config", &session.config, "--json"];
    let output = run("segments=0", &arguments);
    assert_eq!(output.status.code(), Some(0));
    let last = lines(&output.stdout).pop().unwrap();
    assert_eq!(last["run_directory"], Value::Null);
    assert_eq!(last["artifact_paths"], json!([]));
    let output = run("segments=0", &arguments[..3]);
    assert!(text(&output.stdout).ends_with("0 rejected\nNo run directory retained.\n"));
}

#[test]
fn a_failed_session_ends_with_its_totals_and_its_error() {
    let session = Session::new();
    let arguments = ["record", "--config", &session.config, "--json"];
    let output = run("segments=2 cameras-lost", &arguments);
    assert_eq!(output.status.code(), Some(1));
    let last = lines(&output.stdout).pop().unwrap();
    assert_eq!(last["event"], "error");
    assert_eq!(last["code"], "acquisition_failed");
    assert_eq!(last["summary"]["saved_valid"], 2);
    let message = "Recording failed: the cameras did not come back";
    assert_eq!(last["message"], message);
    assert!(text(&output.stderr).ends_with(&format!("{message}\n")));

    for (scenario, code) in [("interrupted", 130), ("no-driver", 3)] {
        let output = run(scenario, &arguments);
        assert_eq!(output.status.code(), Some(code), "{scenario}");
        assert_eq!(lines(&output.stdout).len(), 1);
    }
}
