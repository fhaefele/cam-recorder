//! The program as an operator or script starts it, on a machine without cameras.

use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Output, Stdio},
};

fn command(arguments: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cam-recorder"));
    command.args(arguments).stdin(Stdio::null());
    // It names a program that could open a real board.
    command.env_remove("CAM_RECORDER_CAMERA_PROGRAM");
    command
}

fn recorder(arguments: &[&str]) -> Output {
    command(arguments).output().expect("start cam-recorder")
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

fn json_of(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap()
}

/// Runs a usage error and returns its line on stderr without the usage.
fn refused(arguments: &[&str]) -> String {
    let output = recorder(arguments);
    assert_eq!(output.status.code(), Some(2), "{arguments:?}");
    assert!(output.stdout.is_empty(), "{arguments:?}");
    let errors = text(&output.stderr);
    let (_, message) = errors.rsplit_once("Error: ").unwrap();
    assert_eq!(message.lines().count(), 1);
    message.trim_end().into()
}

/// Writes a session file whose recordings would go to `recordings` next to it.
fn session(directory: &Path, recording: &str, hardware: &str) -> String {
    let path = directory.join("session.toml");
    let content = format!(
        "schema_version = 2\n\
         [hardware]\nboard_serial = \"board-7\"\nframe_rate_hz = 125\npulse_width_us = 12\n{hardware}\n\
         [camera]\nroi = [16, 32, 800, 600]\n\
         [camera1]\nhardware_id = \"cam-left\"\n\
         [camera2]\nhardware_id = \"cam-right\"\n\
         [recording]\npre_trigger_frames = 40\npost_trigger_frames = 85\n{recording}\n"
    );
    fs::write(&path, content).unwrap();
    path.to_str().unwrap().into()
}

const WITHOUT_KEYBOARD: &str = "directory = \"recordings\"\nkeyboard_enabled = false";

#[test]
fn no_arguments_show_the_help_with_every_command() {
    let output = recorder(&[]);
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let help = text(&output.stdout);
    let commands = help.split_once("Commands:\n").unwrap().1;
    let commands = commands.split_once("\n\n").unwrap().0;
    let names: Vec<_> = commands
        .lines()
        .map(|line| line.split_whitespace().next().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "check", "debug", "help", "inspect", "list", "record", "self"
        ]
    );
    assert_eq!(output.stdout, recorder(&["--help"]).stdout);
    assert!(!text(&recorder(&["-h"]).stdout).contains("Examples:"));
    assert_eq!(output.stdout, recorder(&["help"]).stdout);
}

#[test]
fn help_can_be_asked_for_in_every_usual_way() {
    for (command, option) in [
        ("list", "--verbose"),
        ("check", "--config <PATH>"),
        ("record", "--json"),
        ("inspect", "--effective-toml"),
    ] {
        let help = recorder(&[command, "--help"]);
        assert!(help.status.success());
        let shown = text(&help.stdout);
        if ["check", "list"].contains(&command) {
            assert!(shown.contains("any other program has"), "{shown}");
        }
        if command == "record" {
            assert!(shown.contains("Ctrl+C again"), "{shown}");
            assert!(shown.contains("auto_recovery"), "{shown}");
        }
        assert!(shown.contains(&format!("Usage: cam-recorder {command} ")));
        assert!(shown.contains(option), "{shown}");
        let short = recorder(&[command, "-h"]);
        assert!(short.status.success());
        assert!(text(&short.stdout).contains(option));
        assert!(short.stdout.len() < help.stdout.len(), "{command}");
        if command == "inspect" {
            assert!(shown.contains("The exit code"));
            assert!(!text(&short.stdout).contains("The exit code"));
        }
        for other in [["help", command], [command, "help"]] {
            assert_eq!(help.stdout, recorder(&other).stdout, "{other:?}");
        }
    }
    let nested = recorder(&["help", "self", "completion"]);
    assert!(text(&nested.stdout).contains("Usage: cam-recorder self completion <SHELL>"));
    let short = recorder(&["self", "completion", "-h"]);
    assert!(short.status.success());
    assert!(short.stdout.len() < nested.stdout.len());
    assert_eq!(
        nested.stdout,
        recorder(&["self", "completion", "help"]).stdout
    );
    assert_eq!(refused(&["help", "nope"]), "unknown help topic: nope");
}

#[test]
fn the_version_wins_over_a_command() {
    let version = concat!("cam-recorder ", env!("CARGO_PKG_VERSION"));
    let expected = format!("{version}\ncommit {}\n", "0".repeat(40));
    for arguments in [&["--version"][..], &["-V"], &["-V", "list"]] {
        let output = recorder(arguments);
        assert!(output.status.success());
        assert_eq!(text(&output.stdout), expected);
    }
}

#[test]
fn wrong_arguments_end_with_exit_code_2_and_one_message() {
    assert!(refused(&["bogus"]).contains("'bogus'"));
    assert!(refused(&["check"]).contains("--config <PATH>"));
    assert!(refused(&["list", "--color=red"]).contains("auto, always, never"));
    assert!(refused(&["list", "--config", "x"]).contains("'--config'"));
    assert!(refused(&["self"]).contains("completion, status, update, repair, uninstall"));
    assert!(refused(&["inspect"]).contains("<PATH>"));
    // Settings come only from the session file.
    assert!(refused(&["record", "--config", "x", "--fps", "30"]).contains("'--fps'"));
    // Part of an option is not enough.
    assert!(refused(&["check", "--conf", "x"]).contains("'--conf'"));
    assert!(refused(&["list", "--verb"]).contains("'--verb'"));
    // One path is not a repeated option.
    assert!(refused(&["inspect", "a.h5", "b.h5"]).contains("'b.h5'"));
    let usage = recorder(&["check"]).stderr;
    assert!(text(&usage).starts_with("Usage: cam-recorder check --config <PATH>\n\nError: "));
}

#[test]
fn programs_get_wrong_arguments_as_json_in_the_form_of_the_command() {
    let output = recorder(&["check", "--json"]);
    assert_eq!(output.status.code(), Some(2));
    let document = json_of(&output.stdout);
    let message = "the following required arguments were not provided: --config <PATH>";
    assert_eq!(text(&output.stderr), format!("Error: {message}\n"));
    assert_eq!(
        document,
        json!({"command_version": 1, "code": "usage_error", "severity": "error", "exit_code": 2,
            "error": {"message": message}})
    );

    let output = recorder(&["record", "--json"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(text(&output.stdout).lines().count(), 1);
    assert_eq!(
        json_of(&output.stdout),
        json!({"event": "error", "event_version": 2, "command_version": 1, "code": "usage_error",
            "severity": "error", "exit_code": 2, "message": message, "error": {"message": message}})
    );

    let output = recorder(&["check", "--json", "-v", "--config", "x", "--color=always"]);
    assert_eq!(json_of(&output.stdout)["code"], "usage_error");
    assert!(!output.stderr.contains(&0x1b));

    // The output is reserved for a session file.
    refused(&["inspect", "--json", "--effective-toml", "x"]);
    // These commands have no such output.
    for (command, key) in [("record", "event"), ("list", "error"), ("check", "error")] {
        let output = recorder(&[command, "--json", "--effective-toml"]);
        assert_eq!(output.status.code(), Some(2));
        let document = json_of(&output.stdout);
        assert_eq!(document["code"], "usage_error", "{command}");
        assert!(!document[key].is_null(), "{command}");
    }
}

/// Otherwise a client that shows only the event hides that a person was not told.
#[cfg(target_os = "linux")]
#[test]
fn a_usage_error_says_that_stderr_took_nothing() {
    for (errors, is_incomplete) in [("/dev/full", true), ("/dev/null", false)] {
        let errors = fs::OpenOptions::new().write(true).open(errors).unwrap();
        let output = command(&["record", "--json"])
            .stderr(errors)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        let event = json_of(&output.stdout);
        assert_eq!(event["code"], "usage_error");
        assert_eq!(event["stderr_incomplete"] == true, is_incomplete, "{event}");
    }
}

#[test]
fn an_exposure_that_is_too_long_is_named_for_every_camera() {
    let directory = tempfile::tempdir().unwrap();
    let long = "[camera]\nexposure_time_us = 8000";
    let path = directory.path().join("session.toml");
    let shown = path.canonicalize().unwrap_or(path.clone());
    let content = fs::read_to_string(session(directory.path(), WITHOUT_KEYBOARD, "")).unwrap();
    fs::write(&path, content.replace("[camera]", long)).unwrap();
    let path = path.to_str().unwrap();
    let shown = shown.display();
    let broken = ["camera1", "camera2"].map(|camera| {
        format!(
            "{camera}.exposure_time_us must be shorter than the frame period (8000.0 us) \
             (got 8000.0 us)"
        )
    });
    let expected = format!("Invalid configuration: {shown}: {}", broken.join("; "));
    let diagnostic = json!({"field": "camera1.exposure_time_us", "actual": 8000.0, "unit": "us",
        "exclusive_maximum": 8000.0});

    let output = recorder(&["check", "--config", path, "--json"]);
    assert_eq!(output.status.code(), Some(2));
    // The search failed as well, so nobody has looked at the outputs.
    let errors = text(&output.stderr);
    assert!(errors.contains(&format!("{expected}; ")), "{errors}");
    assert!(
        errors.contains("nothing has checked the outputs"),
        "{errors}"
    );
    let document = json_of(&output.stdout);
    assert_eq!(document["code"], "invalid_configuration");
    let reasons = &document["operations"]["record"]["reasons"];
    assert_eq!([&reasons[0], &reasons[1]], broken.each_ref());
    assert_eq!(
        document["error"],
        json!({"message": expected, "diagnostic": diagnostic})
    );

    let output = recorder(&["record", "--config", path, "--json"]);
    assert_eq!(output.status.code(), Some(2));
    let event = json_of(&output.stdout);
    assert_eq!(event["event"], "error");
    assert_eq!(event["message"], expected.as_str());
    assert_eq!(event["diagnostic"], diagnostic);

    let output = recorder(&["check", "--config", path]);
    assert_eq!(output.status.code(), Some(2));
    assert!(text(&output.stdout).starts_with("Recording readiness  NOT READY\n"));
    assert!(text(&output.stderr).contains(&format!("{expected}; ")));
}

#[test]
fn a_number_with_too_many_digits_is_described_by_its_size() {
    let directory = tempfile::tempdir().unwrap();
    let path = session(directory.path(), WITHOUT_KEYBOARD, "");
    let digits = "9".repeat(300);
    let content = fs::read_to_string(&path).unwrap();
    let content = content.replace(
        "post_trigger_frames = 85",
        &format!("post_trigger_frames = {digits}"),
    );
    fs::write(&path, content).unwrap();
    let output = recorder(&["check", "--config", &path, "--json"]);
    assert_eq!(output.status.code(), Some(2));
    let error = &json_of(&output.stdout)["error"];
    assert_eq!(
        error["diagnostic"]["field"],
        "recording.post_trigger_frames"
    );
    assert_eq!(error["diagnostic"]["actual"], Value::Null);
    assert_eq!(error["diagnostic"]["actual_bits"], 997);
    assert!(error["message"].as_str().unwrap().contains(&digits));
}

/// An alias can contain an option that the operator then gives again.
#[test]
fn the_last_one_of_a_repeated_option_counts() {
    let directory = tempfile::tempdir().unwrap();
    let path = session(directory.path(), WITHOUT_KEYBOARD, "");
    let discovery = Some(3);
    for arguments in [
        &["list", "--json", "--json"][..],
        &["list", "--color", "always", "--color", "never", "-v", "-v"],
        &["check", "--config", "/no/such/file", "--config", &path],
        &["record", "--json", "--config", &path, "--json"],
    ] {
        let output = recorder(arguments);
        assert_eq!(output.status.code(), discovery, "{arguments:?}");
        assert!(!output.stderr.contains(&0x1b));
    }
    let inspect = &[
        "inspect",
        "a.h5",
        "--json",
        "--json",
        "--color=never",
        "--color=never",
    ];
    assert_eq!(recorder(inspect).status.code(), Some(1));
    let help = ["help", "--color", "always", "--color", "never", "list"];
    assert_eq!(
        recorder(&help).stdout,
        recorder(&["list", "--help", "--help"]).stdout
    );
    assert!(refused(&["check", "--config", &path, "--config"]).contains("--config <PATH>"));
}

#[test]
fn a_recording_directory_that_starts_with_a_tilde_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let recording = "directory = \"~/recordings\"\nkeyboard_enabled = false";
    let path = session(directory.path(), recording, "");
    for command in ["check", "record"] {
        let output = recorder(&[command, "--config", &path]);
        assert_eq!(output.status.code(), Some(2));
        assert!(text(&output.stderr).contains("recording.directory"));
    }
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn keyboard_requests_need_a_terminal_before_anything_is_created() {
    let directory = tempfile::tempdir().unwrap();
    let recording = "directory = \"recordings\"\nkeyboard_enabled = true";
    let path = session(directory.path(), recording, "");
    let output = recorder(&["record", "--config", &path]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        text(&output.stderr).starts_with(
            "Invalid configuration: keyboard requests require an interactive terminal"
        )
    );
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn commands_without_a_camera_program_fail_and_say_how_to_get_it() {
    let directory = tempfile::tempdir().unwrap();
    let path = session(directory.path(), WITHOUT_KEYBOARD, "");
    for arguments in [
        &["list"][..],
        &["check", "--config", &path],
        &["record", "--config", &path],
    ] {
        let output = recorder(arguments);
        assert_eq!(output.status.code(), Some(3));
        // Everything that needs no camera can be checked.
        assert_eq!(output.stdout.is_empty(), arguments[0] != "check");
        let reason = "this recorder was not installed, so it has no camera program";
        let errors = text(&output.stderr);
        let reason = format!("Hardware discovery failed: {reason}");
        assert!(errors.starts_with(&reason), "{errors}");
        let is_unknown = errors.contains("nothing has checked the outputs");
        assert!(is_unknown, "{errors}");
        assert!(errors.contains("CAM_RECORDER_CAMERA_PROGRAM"));
        assert!(errors.contains("Switch off what they control"), "{errors}");
        assert!(errors.contains("cam-recorder list"), "{errors}");
    }
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

/// The viewer tests the rest of the command, which is the same.
#[test]
fn inspect_needs_no_cameras() {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../recording/tests/data");
    for (name, exit_code, code) in [
        ("dropped-frame.h5", 0, "ok"),
        ("make_fixtures.py", 1, "inspection_failed"),
        ("missing.h5", 1, "inspection_failed"),
    ] {
        let path = data.join(name);
        let output = recorder(&["inspect", path.to_str().unwrap(), "--json"]);
        assert_eq!(output.status.code(), Some(exit_code), "{name}");
        assert!(output.stderr.is_empty(), "{name}");
        let report = json_of(&output.stdout);
        assert_eq!(report["code"], code);
        assert_eq!(report["exit_code"], exit_code);
        assert_eq!(report["errors"] == serde_json::json!([]), exit_code == 0);
    }
    let output = recorder(&[
        "inspect",
        data.join("missing.h5").to_str().unwrap(),
        "--effective-toml",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(text(&output.stderr).starts_with("cam-recorder: "));
}

#[test]
fn an_update_needs_an_installation_and_creates_none() {
    let home = tempfile::tempdir().unwrap();
    for arguments in [&["self", "update"][..], &["update"]] {
        let mut command = command(arguments);
        command.env("HOME", home.path()).env_remove("XDG_DATA_HOME");
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let errors = text(&output.stderr);
        assert!(errors.starts_with("cam-recorder self: error: "), "{errors}");
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    }
}

#[test]
fn powershell_gets_code_too() {
    let code = recorder(&["self", "completion", "powershell"]);
    assert!(code.status.success());
    assert!(text(&code.stdout).contains("'--effective-toml'"));
}

#[test]
fn legacy_update_help_names_the_supported_command() {
    let canonical = recorder(&["self", "update", "--help"]);
    assert!(canonical.status.success());
    for words in [
        &["update", "--help"][..],
        &["--", "update", "--help"],
        &["update", "help"],
        &["help", "update"],
        &["help", "--color", "never", "update"],
        &["help", "--color=never", "update"],
        &["help", "--", "update"],
    ] {
        let reply = recorder(words);
        assert!(reply.status.success(), "{words:?}");
        assert!(reply.stderr.is_empty());
        assert_eq!(text(&reply.stdout), text(&canonical.stdout), "{words:?}");
    }
}

#[test]
fn session_help_explains_the_capacity_rename_and_writers() {
    for topic in ["check", "record"] {
        let reply = recorder(&["help", topic]);
        let help = text(&reply.stdout)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        for phrase in [
            "[recording].recording_capacity",
            "writer_workers",
            "Rename boost_mode to recording_capacity",
        ] {
            assert!(help.contains(phrase), "{topic} is missing {phrase}");
        }
    }
}

#[test]
fn abbreviated_json_is_refused_in_the_requested_format() {
    for topic in ["list", "check", "record", "inspect"] {
        let output = recorder(&[topic, "--j", "--color=always", "--unknown"]);
        assert_eq!(output.status.code(), Some(2));
        let report = json_of(&output.stdout);
        assert_eq!(report["code"], "usage_error");
        assert!(report["error"]["message"].as_str().unwrap().contains("--j"));
        assert_eq!(
            report["event"].as_str(),
            (topic == "record").then_some("error")
        );
        assert!(!output.stderr.contains(&0x1b));
    }
    refused(&["inspect", "--effective-toml", "--j", "file.h5"]);
    refused(&["inspect", "--", "--j", "extra"]);
    refused(&["self", "status", "--j"]);
    refused(&["update", "record", "--j"]);
    refused(&["record", "help", "--j"]);
    for raw in ["--eff", "--effective-toml=x"] {
        refused(&["inspect", "--j", raw, "file.h5"]);
    }
    let report = recorder(&["record", "--j=x", "--color=always"]);
    assert_eq!(json_of(&report.stdout)["event"], "error");
    assert!(!report.stderr.contains(&0x1b));
}
