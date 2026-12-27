use serde_json::Value;
use std::{
    path::Path,
    process::{Command, Output, Stdio},
};

fn command(arguments: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cam-recorder-viewer"));
    command.args(arguments);
    command
}

fn viewer(arguments: &[&str]) -> Output {
    let output = command(arguments).output();
    output.expect("start cam-recorder-viewer")
}

fn recording(name: &str) -> String {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../recording/tests/data");
    data.join(name).to_str().unwrap().to_owned()
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

fn refused(arguments: &[&str]) -> String {
    let output = viewer(arguments);
    assert_eq!(output.status.code(), Some(2), "{arguments:?}");
    assert!(output.stdout.is_empty());
    text(&output.stderr).into()
}

#[test]
fn version_names_the_command_and_release() {
    let output = viewer(&["--version"]);
    assert!(output.status.success());
    assert_eq!(
        text(&output.stdout),
        concat!("cam-recorder-viewer ", env!("CARGO_PKG_VERSION"), "\n")
    );
}

#[test]
fn without_arguments_it_explains_itself() {
    let output = viewer(&[]);
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let help = text(&output.stdout);
    for part in [
        "--directory",
        "--watch",
        "--port",
        "inspect",
        "self",
        "update",
    ] {
        assert!(help.contains(part), "{part}\n{help}");
    }
    assert_eq!(output.stdout, viewer(&["help"]).stdout);
    // Everything about `inspect` is the same in both programs.
    let help = viewer(&["inspect", "help"]);
    assert!(text(&help.stdout).contains("Usage: cam-recorder-viewer inspect "));
}

#[test]
fn wrong_arguments_are_a_usage_error() {
    assert!(refused(&["--no-such-option"]).contains("--no-such-option"));
    assert!(refused(&["--port", "99999", "a.h5"]).contains("0..=65535"));
    assert!(refused(&["--port", "0x", "a.h5"]).contains("0x"));
    assert!(refused(&["--watch", "a.h5"]).contains("--directory <DIR>"));
    assert!(refused(&["--recursive", "a.h5"]).contains("--directory <DIR>"));
    assert!(refused(&["--no-browser"]).contains("<FILE|--directory <DIR>>"));
    let directory = env!("CARGO_MANIFEST_DIR");
    assert!(refused(&[directory]).contains(&format!("use --directory {directory}")));
    let output = viewer(&["inspect", "--json"]);
    assert_eq!(output.status.code(), Some(2));
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["code"], "usage_error");
    let message = document["error"]["message"].as_str().unwrap();
    assert!(message.contains("<PATH>"));
}

/// A signal would end it without a message.
#[cfg(unix)]
#[test]
fn a_limit_for_the_size_of_files_is_an_error_of_the_output() {
    let directory = tempfile::tempdir().unwrap();
    let report = directory.path().join("report");
    let output = Command::new("sh")
        .args(["-c", "ulimit -f 0; exec \"$@\" > \"$REPORT\"", "sh"])
        .arg(env!("CARGO_BIN_EXE_cam-recorder-viewer"))
        .args(["inspect", "--json"])
        .env("REPORT", &report)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{:?}", output.status);
    assert!(text(&output.stderr).contains("Cannot write the output: "));
    assert_eq!(std::fs::read(report).unwrap(), b"");
}

#[test]
fn a_directory_cannot_have_an_embedded_session_file() {
    let directory = env!("CARGO_MANIFEST_DIR");
    let errors = refused(&["inspect", "--effective-toml", directory]);
    assert_eq!(
        errors.trim_end(),
        "cam-recorder-viewer: --effective-toml requires one HDF5 file, not a directory"
    );
}

/// Remove the cases for playback when the viewer can play recordings.
#[test]
fn commands_without_their_work_fail_and_say_so() {
    for (arguments, reason) in [
        (&["a.h5"][..], "this version cannot play recordings yet"),
        (
            &["b.h5", "--port", "0", "a.h5", "--no-browser"],
            "this version cannot play",
        ),
        (&["self", "update"], "there is no release source yet"),
        // The last one of a repeated option counts.
        (
            &[
                "--port=7",
                "--port=8",
                "--directory=a",
                "--directory=b",
                "--watch",
                "--watch",
            ],
            "this version cannot play",
        ),
        (&["update"], "there is no release source yet"),
    ] {
        let output = viewer(arguments);
        assert_eq!(output.status.code(), Some(1), "{arguments:?}");
        assert!(output.stdout.is_empty());
        let errors = text(&output.stderr);
        assert!(errors.starts_with("cam-recorder-viewer"), "{errors}");
        assert!(errors.contains(reason), "{errors}");
    }
}

/// Scripts depend on what the exit code does not say.
#[test]
fn the_help_of_inspect_says_what_the_exit_code_means() {
    let output = viewer(&["inspect", "--help"]);
    assert!(output.status.success());
    let help = text(&output.stdout).split_whitespace();
    let help = help.collect::<Vec<_>>().join(" ");
    for statement in [
        "The exit code is 1 if something cannot be read, is damaged or contradicts itself.",
        "It is 0 for a recording that lost frames, that is unfinished or that was not published.",
        "Read `published`, `recording.capture_complete` and `recording.valid` in the JSON report",
        "Read `outcome` and `requests` in its JSON report.",
    ] {
        assert!(help.contains(statement), "{statement}\n{help}");
    }
}

/// `--effective-toml` promises the stored text or nothing on stdout.
#[test]
fn a_session_file_and_a_report_exclude_each_other() {
    let errors = refused(&["inspect", "a.h5", "--json", "--effective-toml"]);
    assert!(errors.contains("'--json' cannot be used with"), "{errors}");
}

#[test]
fn inspect_reports_a_sound_file_with_success() {
    let path = recording("dropped-frame.h5");
    let output = viewer(&["inspect", &path, "--json"]);
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["recording"]["valid"], false);
    assert_eq!(report["recording"]["completion_state"], "complete");
    let outcome = ["command_version", "code", "severity", "exit_code"].map(|key| &report[key]);
    assert_eq!(
        serde_json::json!(outcome),
        serde_json::json!([1, "ok", "info", 0])
    );

    let output = viewer(&["inspect", &path]);
    assert!(output.status.success());
    assert!(text(&output.stdout).contains("capture complete=yes; valid=no"));
}

#[test]
fn inspect_reports_a_session_directory() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_str().unwrap();
    let session = Path::new(env!("CARGO_MANIFEST_DIR")).join("../events/tests/session.jsonl");
    let session = std::fs::read_to_string(session).unwrap();
    // The recorder is still at work, or the recordings that it stored are gone.
    let start = session.split_inclusive('\n').next().unwrap();
    for (log, outcome, exit_code, code) in [
        (start, "unknown", 0, "ok"),
        (&*session, "inconsistent", 1, "inspection_failed"),
    ] {
        std::fs::write(directory.path().join("runtime.jsonl"), log).unwrap();
        let output = viewer(&["inspect", path, "--json"]);
        assert_eq!(output.status.code(), Some(exit_code), "{outcome}");
        assert!(output.stderr.is_empty());
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["kind"], "session");
        assert_eq!(report["outcome"], outcome);
        assert_eq!(report["code"], code);
        assert_eq!(report["exit_code"], exit_code);
        let output = viewer(&["inspect", path]);
        assert_eq!(output.status.code(), Some(exit_code));
        assert!(text(&output.stdout).contains(&format!("Outcome: {outcome}")));
    }
}

#[test]
fn inspect_prints_a_report_about_a_file_that_is_no_recording() {
    let path = recording("make_fixtures.py");
    let output = viewer(&["inspect", &path, "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["code"], "inspection_failed");
    assert_eq!(report["errors"].as_array().unwrap().len(), 1);
    assert_eq!(
        report["size_bytes"],
        std::fs::metadata(&path).unwrap().len()
    );

    let output = viewer(&["inspect", &path]);
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stdout).contains("  Error: "));
}

#[test]
fn the_embedded_session_file_is_printed_alone_or_not_at_all() {
    let output = viewer(&["inspect", &recording("valid.h5"), "--effective-toml"]);
    assert!(output.status.success());
    assert_eq!(
        text(&output.stdout),
        "schema_version = 2\n# måling\n[camera1]\nhardware_id = \"SYN-A\"\n"
    );
    for (name, exit_code) in [("make_fixtures.py", 1), ("missing.h5", 1), ("", 2)] {
        let output = viewer(&["inspect", &recording(name), "--effective-toml"]);
        assert_eq!(output.status.code(), Some(exit_code), "{name}");
        assert!(output.stdout.is_empty());
        assert!(text(&output.stderr).starts_with("cam-recorder-viewer: "));
    }
}

/// The recorder left the file before its last step.
#[test]
fn unfinished_and_unpublished_recordings_are_no_failure_but_named() {
    let directory = tempfile::tempdir().unwrap();
    let unpublished = directory.path().join("clip.incomplete.h5");
    std::fs::copy(recording("valid.h5"), &unpublished).unwrap();
    let unpublished = unpublished.to_str().unwrap();
    let unfinished = recording("unfinished.incomplete.h5");
    for (path, complete) in [(unpublished, true), (&unfinished, false)] {
        let output = viewer(&["inspect", path, "--json"]);
        assert_eq!(output.status.code(), Some(0));
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["published"], false);
        assert_eq!(report["recording"]["capture_complete"], complete);
    }
}

/// The parser of TOML repeats a part of the text in its message.
#[test]
fn a_damaged_session_file_cannot_control_the_terminal() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("clip\u{202e}.h5");
    let mut bytes = std::fs::read(recording("valid.h5")).unwrap();
    let stored = b"schema_version = 2\n# m";
    let start = bytes.windows(stored.len()).position(|b| b == stored);
    let start = start.unwrap();
    bytes[start..][..stored.len()].copy_from_slice(b"schema_version = \x1b[2J=");
    std::fs::write(&path, bytes).unwrap();
    let output = viewer(&["inspect", path.to_str().unwrap(), "--effective-toml"]);
    assert_eq!(output.status.code(), Some(1));
    let message = text(&output.stderr).trim_end();
    assert!(message.contains("line 1: "), "{message:?}");
    assert!(message.contains("clip\\u{202e}.h5"), "{message:?}");
    assert!(!message.contains(char::is_control), "{message:?}");
}

#[test]
fn a_reader_that_stops_reading_is_no_failure() {
    let path = recording("valid.h5");
    let mut child = command(&["inspect", &path])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stderr.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn output_that_cannot_be_written_is_a_failure() {
    let full = std::fs::File::options()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let path = recording("valid.h5");
    let output = command(&["inspect", &path, "--json"])
        .stdout(full)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("Cannot write the output: "));
}
