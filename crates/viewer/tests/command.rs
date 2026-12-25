use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

fn command(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cam-recorder-viewer"));
    command.args(args);
    command
}

fn viewer(args: &[&str]) -> Output {
    command(args).output().expect("start cam-recorder-viewer")
}

fn recording(name: &str) -> String {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../recording/tests/data");
    let path: PathBuf = data.join(name);
    path.to_str().unwrap().to_owned()
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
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
    assert!(text(&output.stdout).contains("inspect"));
    assert!(output.stderr.is_empty());
}

#[test]
fn unknown_options_are_a_usage_error() {
    let output = viewer(&["--no-such-option"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(text(&output.stderr).contains("--no-such-option"));
}

#[test]
fn usage_errors_are_also_json_for_programs() {
    let output = viewer(&["inspect", "a.h5", "--json", "--effective-toml"]);
    assert_eq!(output.status.code(), Some(2));
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["code"], "usage_error");
    assert_eq!(document["exit_code"], 2);
    assert!(
        document["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--json")
    );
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
    assert!(text(&output.stderr).contains("cannot write the output"));
}
