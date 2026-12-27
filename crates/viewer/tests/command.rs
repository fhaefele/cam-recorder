use serde_json::Value;
use std::process::{Command, Output};

fn viewer(arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cam-recorder-viewer"))
        .args(arguments)
        .output()
        .expect("start cam-recorder-viewer")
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

/// Remove this test when the viewer can read recordings.
#[test]
fn commands_without_their_work_fail_and_say_so() {
    for (arguments, reason) in [
        (&["a.h5"][..], "this version cannot play recordings yet"),
        (
            &["b.h5", "--port", "0", "a.h5", "--no-browser"],
            "this version cannot play",
        ),
        (
            &["inspect", "a.h5"],
            "a.h5: this version cannot read recordings yet",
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
