//! The commands with invented cameras, in a process of their own with real
//! pipes, files and terminals.

use cam_recorder_events::{LogReader, RecordingSummary, SessionEnd};
use rustix::{
    fs::{Mode, OFlags, open},
    process::{Pid, Signal, kill_process},
    pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
    termios::{Winsize, tcsetwinsize},
};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{self, PipeReader, PipeWriter, Read, Write, pipe},
    path::PathBuf,
    process::{Child, Command, ExitStatus, Output, Stdio},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

const PROGRAM: &str = env!("CARGO_BIN_EXE_cam-recorder-simulated");
/// The longest line that a pipe takes in one piece, with its end.
const PIPE_BUF: usize = 4096;

/// A command that is ended with exit code 137 if it hangs.
fn command(scenario: &str, arguments: &[&str]) -> Command {
    let mut command = Command::new("timeout");
    command
        .args(["--foreground", "--signal=KILL", "60", PROGRAM])
        .args(arguments)
        .env("SIMULATION", scenario)
        .env_remove("NO_COLOR")
        .env("TERM", "xterm")
        .stdin(Stdio::null());
    command
}

fn run(scenario: &str, arguments: &[&str]) -> Output {
    command(scenario, arguments).output().unwrap()
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

/// A pipe whose reader has already left.
fn closed_pipe() -> Stdio {
    pipe().unwrap().1.into()
}

fn full_disk() -> Stdio {
    File::options()
        .write(true)
        .open("/dev/full")
        .unwrap()
        .into()
}

/// A session file and the directory for its recordings.
struct Session {
    directory: TempDir,
    config: String,
}

impl Session {
    fn new() -> Self {
        Self::with("recordings", 1)
    }

    fn with(recordings: &str, recording_capacity: u64) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("session.toml");
        let content = format!(
            "schema_version = 2\n\
             [hardware]\nboard_serial = \"board-7\"\nframe_rate_hz = 125\npulse_width_us = 12\n\
             [camera]\nroi = [16, 32, 800, 600]\n\
             [camera1]\nhardware_id = \"cam-left\"\n\
             [camera2]\nhardware_id = \"cam-right\"\n\
             [recording]\ndirectory = \"{recordings}\"\nfilename = \"clip-<recording:04>\"\n\
             keyboard_enabled = false\nfront_gpio_enabled = true\n\
             pre_trigger_frames = 40\npost_trigger_frames = 85\n\
             recording_capacity = {recording_capacity}\n"
        );
        fs::write(&config, content).unwrap();
        let config = config.to_str().unwrap().into();
        Self { directory, config }
    }

    /// What the only run left on the disk.
    fn run_directory(&self) -> PathBuf {
        let recordings = self.directory.path().join("recordings");
        let mut runs = fs::read_dir(recordings).unwrap();
        let run = runs.next().unwrap().unwrap().path();
        assert!(runs.next().is_none());
        run
    }

    /// The names and contents of all recordings, and the names of all events.
    fn recorded(&self) -> (Vec<(String, String)>, Vec<String>, RecordingSummary) {
        let run = self.run_directory();
        let mut recordings: Vec<_> = fs::read_dir(&run)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "h5"))
            .map(|path| {
                let name = path.file_name().unwrap().to_str().unwrap().to_owned();
                (name, fs::read_to_string(&path).unwrap())
            })
            .collect();
        recordings.sort();
        let log = fs::read(run.join("runtime.jsonl")).unwrap();
        let events = lines(&log)
            .iter()
            .map(|line| line["event"].as_str().unwrap().to_owned())
            .collect();
        let mut reader = LogReader::new(&*log);
        assert!(reader.by_ref().all(|entry| entry.content.is_ok()));
        let SessionEnd::Stopped(summary) = reader.session_end() else {
            panic!("{:?}", reader.session_end());
        };
        (recordings, events, summary)
    }
}

fn lines(text: &[u8]) -> Vec<Value> {
    let lines = text.split_inclusive(|&byte| byte == b'\n');
    lines
        .map(|line| {
            assert_eq!(line.last(), Some(&b'\n'), "a cut line");
            serde_json::from_slice(line).unwrap()
        })
        .collect()
}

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

/// A pipe that holds one page and is full already.
fn full_pipe() -> (PipeReader, PipeWriter) {
    let (reader, mut writer) = pipe().unwrap();
    rustix::pipe::fcntl_setpipe_size(&writer, PIPE_BUF).unwrap();
    writer.write_all(&[b'z'; PIPE_BUF]).unwrap();
    (reader, writer)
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

#[test]
fn a_session_without_its_totals_is_no_success() {
    let session = Session::new();
    let arguments = ["record", "--config", &session.config, "--json"];
    let output = run("no-totals", &arguments);
    assert_eq!(output.status.code(), Some(1));
    let last = lines(&output.stdout).pop().unwrap();
    assert_eq!(last["code"], "recording_failed");
}

/// Waits until the session log has the event.
fn wait_for(session: &Session, event: &str) {
    let started = Instant::now();
    loop {
        let recordings = session.directory.path().join("recordings");
        let run = fs::read_dir(recordings)
            .ok()
            .and_then(|mut runs| runs.next());
        let log = run.map(|run| run.unwrap().path().join("runtime.jsonl"));
        let log = log.and_then(|log| fs::read_to_string(log).ok());
        if log.is_some_and(|log| log.contains(&format!("\"event\":\"{event}\""))) {
            return;
        }
        assert!(started.elapsed() < Duration::from_secs(30), "no {event}");
        thread::sleep(Duration::from_millis(2));
    }
}

/// Starts the program itself, so that signals reach it directly.
fn start(scenario: &str, session: &Session) -> Command {
    let mut command = Command::new(PROGRAM);
    command
        .args(["record", "--config", &session.config, "--json"])
        .env("SIMULATION", scenario)
        .stdin(Stdio::null());
    command
}

fn end_of(mut child: Child) -> ExitStatus {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if started.elapsed() > Duration::from_secs(30) {
            child.kill().unwrap();
            panic!("it hangs");
        }
        thread::sleep(Duration::from_millis(2));
    }
}

fn signal(child: &Child, signal: Signal) {
    kill_process(Pid::from_child(child), signal).unwrap();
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

/// Every command can be asked for its output in every form.
#[test]
fn what_the_camera_library_prints_is_never_on_stdout() {
    let session = Session::new();
    let config = ["--config", &session.config];
    for command in ["list", "check", "record"] {
        for form in [&["--json"][..], &["--verbose"], &["--color=always"]] {
            for scenario in ["", "no-driver"] {
                let mut arguments = vec![command];
                arguments.extend(config.iter().filter(|_| command != "list"));
                arguments.extend(form);
                let output = run(scenario, &arguments);
                let shown = format!("{scenario} {arguments:?}");
                assert!(!text(&output.stdout).contains("NOTICE"), "{shown}");
                let vendor_lines = "Camera program: NOTICE\\u{1b}[2J board 0 opened\n\
                     Camera program: {\"event\": \"finished\"}\n";
                let is_shown = text(&output.stderr).contains(vendor_lines);
                // A successful report needs no explanation.
                let expected =
                    command == "record" || scenario == "no-driver" || form == ["--verbose"];
                assert_eq!(is_shown, expected, "{shown}");
            }
        }
    }
}

#[test]
fn a_report_whose_reader_leaves_ends_quietly_with_its_exit_code() {
    let session = Session::new();
    let check = ["check", "--config", &session.config];
    let shown: [(&str, &[&str], i32); 11] = [
        ("", &["list"], 0),
        ("", &["list", "--json"], 0),
        ("no-driver", &["list", "--json"], 3),
        ("", &check, 0),
        ("camera-missing", &check, 3),
        (
            "camera-missing",
            &["check", "--json", "--config", &session.config],
            3,
        ),
        ("", &["check", "--json"], 2),
        ("", &["inspect", "--json", "a.h5"], 1),
        ("", &["--help"], 0),
        ("", &["--version"], 0),
        ("", &["self", "completion", "zsh"], 0),
    ];
    for (scenario, arguments, code) in shown {
        let normal = run(scenario, arguments);
        assert_eq!(normal.status.code(), Some(code), "{arguments:?}");
        let closed = command(scenario, arguments).stdout(closed_pipe()).output();
        let closed = closed.unwrap();
        assert_eq!(closed.status.code(), Some(code), "{arguments:?}");
        // Failures are reported as always, but the closed pipe is not mentioned.
        assert_eq!(text(&closed.stderr), text(&normal.stderr));

        let silent = command(scenario, arguments)
            .stdout(closed_pipe())
            .stderr(closed_pipe())
            .status();
        assert_eq!(silent.unwrap().code(), Some(code), "{arguments:?}");
    }
}

#[test]
fn a_report_that_cannot_be_stored_is_no_success() {
    for (scenario, code) in [("", 1), ("no-driver", 3)] {
        let mut command = command(scenario, &["list", "--json"]);
        let output = command.stdout(full_disk()).output().unwrap();
        assert_eq!(output.status.code(), Some(code));
        let errors = text(&output.stderr);
        assert!(errors.contains("Cannot write the output: "), "{errors}");
        assert!(!errors.contains("panicked"));
    }
}

#[test]
fn an_inventory_has_the_documented_keys_and_the_order_of_the_connectors() {
    let output = run("", &["list", "--json", "--color=always"]);
    assert!(output.stderr.is_empty());
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["code"], "ok");
    assert_eq!(
        document["supported_frame_trigger_sources"],
        json!(["internal"])
    );
    assert_eq!(
        document["boards"],
        json!([{"serial": "5a5a0001", "interface_id": "SYN-Quad SN_5a5a0001", "model": "SYN-Quad",
            "applet": "SynArea"}])
    );
    let cameras = document["cameras"].as_array().unwrap();
    let ports: Vec<_> = cameras.iter().map(|camera| &camera["cxp_port"]).collect();
    assert_eq!(json!(ports), json!([1, 2, null]));
    assert_eq!(
        cameras[0],
        json!({
            "serial": "syn-a", "model": "SYN-5MP", "friendly_name": "SYN-5MP (syn-a)",
            "board_interface_id": "SYN-Quad SN_5a5a0001", "port": "0",
            "gpio_routing": {"area_trigger_mode": "generator", "trigger_input_source": null,
                "trigger_input_polarity": null, "cxp_link_trigger_source": "trgtolink",
                "trigger_state": "active", "pulse_width_us": null},
            "frame_trigger_capabilities": {"internal_generator": true, "external_input": false},
            "image_shape": [2048, 2448], "pixel_format": "Mono8", "exposure_us": 3000.0,
            "allocated_buffer_count": 10, "cxp_port": 1, "device_id": "syn-a-SynArea-0",
            "capabilities": {
                "pixel_formats": ["Mono8", "Mono12"],
                "numeric": {
                    "exposure_us": {"minimum": 1.0, "maximum": 10_000_000.0, "increment": 1.0},
                    "frame_rate_hz": {"minimum": 1.0, "maximum": null, "increment": null},
                },
                "boolean": ["reverse_x"],
            },
        })
    );
}

#[test]
fn an_operator_sees_the_connected_hardware() {
    let expected = "\
Detected frame grabbers
  Frame grabber  Serial    Model     Applet
  1              5a5a0001  SYN-Quad  SynArea

Detected cameras
  Camera    Serial  Model    Frame grabber  CXP port
  Camera 1  syn-a   SYN-5MP  1              1
  Camera 2  syn-b   SYN-5MP  1              2
  Unknown   syn-c   SYN-5MP  1              unknown

Frame Trigger support in cam-recorder: internal generator only.
Some cameras do not report an internal generator. See --verbose.
";
    assert_eq!(text(&run("", &["list"]).stdout), expected);
    let details = "\
    Name: SYN-5MP (syn-b)
    Port: 1
    Device ID: syn-b-SynArea-1
    Hardware Frame Trigger capabilities: internal generator
    Current route: generator  /  unknown input  /  trgtolink  /  active
";
    assert!(text(&run("", &["list", "-v"]).stdout).contains(details));
    let output = run("nothing-connected", &["list"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        text(&output.stdout),
        "No frame grabbers found.\n\nNo cameras found.\n"
    );
}

fn check(session: &Session, scenario: &str) -> (Option<i32>, Value) {
    let output = run(scenario, &["check", "--json", "--config", &session.config]);
    let document = serde_json::from_slice(&output.stdout).unwrap();
    (output.status.code(), document)
}

#[test]
fn a_check_reports_everything_and_changes_nothing() {
    let session = Session::new();
    let (code, document) = check(&session, "");
    assert_eq!(code, Some(0));
    let root = session.directory.path().canonicalize().unwrap();
    assert_eq!(document["code"], "ok");
    assert_eq!(
        document["operations"],
        json!({"record": {"status": "ready", "reasons": []}})
    );
    assert_eq!(
        document["hardware_comparisons"][1],
        json!({"name": "camera2.hardware_id", "expected": "cam-right", "actual": ["cam-right"],
            "passed": true})
    );
    assert_eq!(document["timing_checks"].as_array().unwrap().len(), 3);
    assert_eq!(
        document["timing_checks"][2],
        json!({"name": "hardware.pulse_width_us", "expected": "< 8000.0", "actual": 12.0,
            "passed": true, "exclusive_maximum": 8000.0, "unit": "us"})
    );
    // Two cameras with 800 x 600 samples of one byte and 125 frames.
    let resources = document["recording_resources"].as_object().unwrap();
    assert_eq!(resources.len(), 13);
    assert_eq!(resources["completed_segment_bytes"], 120_000_000);
    assert_eq!(resources["acquisition_buffer_bytes"], 9_600_000);
    assert_eq!(resources["acquisition_buffer_bytes_complete"], true);
    assert!(resources["available_memory_bytes"].as_u64().unwrap() > 0);
    assert_eq!(
        document["output_access"],
        json!({"status": "ready", "reasons": []})
    );
    assert_eq!(document["output_directory"], json!(root.join("recordings")));
    assert_eq!(document["will_create_directory"], true);
    assert_eq!(document["retained_probe_path"], Value::Null);
    assert_eq!(
        document["configuration_path"],
        json!(root.join("session.toml"))
    );
    assert_eq!(document["configuration_sha256"].as_str().unwrap().len(), 64);
    let settings = &document["resolved_configuration"];
    assert_eq!(settings["camera2"]["hardware_id"], "cam-right");
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

    let output = run("", &["check", "-v", "--config", &session.config]);
    let shown = text(&output.stdout);
    for line in [
        "Recording readiness  READY\n",
        "  Session: 2 cameras at 125.0 Hz  /  40 pre + 85 post frames\n",
        "  Hardware checks: 2/2 passed\n",
        "  Timing checks: 3/3 passed\n",
        "/recordings)  record will create this directory\n",
        "  Disk per recording: 114.4 MiB estimated / ",
        "  PASS  camera1.exposure_time_us  (expected < 8000.0, found ",
        "  completed_segment_bytes: 120,000,000\n",
        "Example recording filename (illustrative): clip-0001.h5\n",
    ] {
        assert!(shown.contains(line), "{line}\n{shown}");
    }
}

#[test]
fn a_check_says_what_is_missing_and_prefers_the_hardware_as_the_outcome() {
    let session = Session::new();
    let (code, document) = check(&session, "camera-missing");
    assert_eq!(code, Some(3));
    assert_eq!(document["code"], "hardware_unavailable");
    let reasons = &document["operations"]["record"]["reasons"];
    assert_eq!(
        *reasons,
        json!(["configured hardware or camera capabilities do not support this session"])
    );
    let resources = &document["recording_resources"];
    assert_eq!(resources["acquisition_buffer_bytes_complete"], false);
    let output = run("camera-missing", &["check", "--config", &session.config]);
    let shown = text(&output.stdout);
    assert!(shown.starts_with("Recording readiness  NOT READY\n"));
    assert!(shown.contains("  Hardware checks: 1/2 passed\n"));
    assert!(shown.contains(
        "\nHardware comparisons\n  FAIL  camera2.hardware_id  (expected cam-right, found none)\n"
    ));
    assert!(!shown.contains("PASS"));

    // More than any test machine has.
    let session = Session::with("recordings", 10_000_000);
    let (code, document) = check(&session, "");
    assert_eq!(code, Some(1));
    assert_eq!(document["code"], "resources_unavailable");
    let reasons = |document: &Value| {
        let reasons = document["operations"]["record"]["reasons"].as_array();
        let reasons = reasons
            .unwrap()
            .iter()
            .map(|reason| reason.as_str().unwrap());
        reasons.map(str::to_owned).collect::<Vec<_>>()
    };
    let shortages = reasons(&document);
    assert!(shortages[0].starts_with("record estimate exceeds available memory ("));
    assert!(shortages[1].starts_with("record estimate exceeds free disk space ("));
    let (code, document) = check(&session, "camera-missing");
    assert_eq!(code, Some(3));
    assert_eq!(reasons(&document).len(), 3);

    let session = Session::with("session.toml/below-a-file", 1);
    for (scenario, code, name, count) in [
        ("", 1, "resources_unavailable", 1),
        ("camera-missing", 3, "hardware_unavailable", 2),
    ] {
        let (exit_code, document) = check(&session, scenario);
        assert_eq!((exit_code, &document["code"]), (Some(code), &json!(name)));
        assert_eq!(
            document["hardware_comparisons"].as_array().unwrap().len(),
            2
        );
        let reasons = reasons(&document);
        assert_eq!(reasons.len(), count);
        let expected = "Cannot access recording directory ";
        assert!(reasons[count - 1].starts_with(expected), "{reasons:?}");
        assert_eq!(
            document["output_access"]["reasons"],
            json!([reasons[count - 1]])
        );
    }
}

/// Uses the image of a program that the system has mounted read-only.
#[test]
fn a_check_on_a_read_only_disk_still_reports_everything() {
    let mounts = fs::read_to_string("/proc/self/mounts").unwrap();
    let mut images = mounts.lines().filter_map(|mount| {
        let mut fields = mount.split(' ').skip(1);
        let directory = fields.next()?;
        (fields.next()? == "squashfs" && fs::read_dir(directory).is_ok()).then_some(directory)
    });
    let Some(directory) = images.next() else {
        // The macros would hide this in a test that succeeds.
        let note = b"skipped: this machine has no squashfs mount\n";
        io::stderr().write_all(note).unwrap();
        return;
    };
    let session = Session::with(directory, 1);
    for (scenario, code, count) in [("camera-missing", 3, 3), ("", 1, 2)] {
        let (exit_code, document) = check(&session, scenario);
        assert_eq!(exit_code, Some(code));
        let reasons = &document["operations"]["record"]["reasons"];
        let reasons = reasons.as_array().unwrap();
        assert_eq!(reasons.len(), count, "{reasons:?}");
        assert_eq!(
            reasons[0],
            format!(
                "Cannot measure free disk space at {directory}: \
                 the file system is mounted read-only"
            )
        );
        let probe = reasons.last().unwrap().as_str().unwrap();
        assert!(probe.starts_with("Cannot prepare ") && probe.contains("Read-only file system"));
        let comparisons = document["hardware_comparisons"].as_array().unwrap();
        assert_eq!(comparisons.len(), 2);
        assert_eq!(document["output_access"]["status"], "failed");
        assert_eq!(
            document["recording_resources"]["free_disk_bytes"],
            Value::Null
        );
    }
}

/// Runs a command in a terminal of that width and returns what it shows.
fn in_terminal(columns: u16, command: &mut Command) -> String {
    let screen = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    grantpt(&screen).unwrap();
    unlockpt(&screen).unwrap();
    let name = ptsname(&screen, Vec::new()).unwrap();
    let flags = OFlags::RDWR | OFlags::NOCTTY;
    let terminal = File::from(open(name, flags, Mode::empty()).unwrap());
    let size = Winsize {
        ws_row: 24,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    tcsetwinsize(&terminal, size).unwrap();
    command
        .stdout(terminal.try_clone().unwrap())
        .stderr(terminal);
    let mut child = command.spawn().unwrap();
    // Only the program still has the terminal, so reading ends with it.
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let mut shown = Vec::new();
    let mut screen = File::from(screen);
    let mut buffer = [0; 4096];
    loop {
        match screen.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => shown.extend(&buffer[..read]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            // Linux reports the end of a terminal like this.
            Err(_) => break,
        }
    }
    child.wait().unwrap();
    text(&shown).replace("\r\n", "\n")
}

#[test]
fn colour_is_for_terminals_and_for_those_who_ask() {
    let colored = |shown: &str| shown.contains("\x1b[");
    for arguments in [&["list"][..], &["list", "--help"], &["help", "list"]] {
        assert!(colored(&in_terminal(80, &mut command("", arguments))));
        let mut plain = command("", arguments);
        assert!(!colored(&in_terminal(80, plain.env("NO_COLOR", "1"))));
        let mut dumb = command("", arguments);
        assert!(!colored(&in_terminal(80, dumb.env("TERM", "dumb"))));
        let mut never = command("", arguments);
        assert!(!colored(&in_terminal(80, never.arg("--color=never"))));

        assert!(!colored(text(&run("", arguments).stdout)));
        let mut always = command("", arguments);
        let always = always.arg("--color=always").env("NO_COLOR", "1").output();
        assert!(colored(text(&always.unwrap().stdout)));
    }
    let json = &mut command("no-driver", &["list", "--json", "--color=always"]);
    assert!(!colored(&in_terminal(80, json)));
}

#[test]
fn help_is_wrapped_only_for_a_terminal() {
    let widest = |shown: &str| shown.lines().map(str::len).max().unwrap();
    let help = || {
        let mut command = command("", &["record", "--help"]);
        command.env("NO_COLOR", "1");
        command
    };
    assert!(
        widest(&in_terminal(60, &mut help())) <= 60 + 40,
        "paragraphs are wrapped"
    );
    assert!(widest(&in_terminal(300, &mut help())) <= 100);
    assert!(widest(text(&help().output().unwrap().stdout)) > 100);
}
