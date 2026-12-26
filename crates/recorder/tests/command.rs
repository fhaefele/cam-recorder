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
        ["check", "help", "inspect", "list", "record", "self"]
    );
    assert_eq!(output.stdout, recorder(&["--help"]).stdout);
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
        assert!(shown.contains(&format!("Usage: cam-recorder {command} ")));
        assert!(shown.contains(option), "{shown}");
        for other in [["help", command], [command, "help"], [command, "-h"]] {
            assert_eq!(help.stdout, recorder(&other).stdout, "{other:?}");
        }
    }
    let nested = recorder(&["help", "self", "completion"]);
    assert!(text(&nested.stdout).contains("Usage: cam-recorder self completion <SHELL>"));
    assert_eq!(
        nested.stdout,
        recorder(&["self", "completion", "help"]).stdout
    );
    assert_eq!(refused(&["help", "nope"]), "unknown help topic: nope");
}

#[test]
fn the_version_wins_over_a_command() {
    let expected = concat!("cam-recorder ", env!("CARGO_PKG_VERSION"), "\n");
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
    assert!(refused(&["self"]).contains("completion, update"));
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
}

#[test]
fn a_session_file_that_cannot_be_used_is_refused_before_the_cameras() {
    let directory = tempfile::tempdir().unwrap();
    let long = "[camera]\nexposure_time_us = 8000";
    let path = directory.path().join("session.toml");
    let shown = path.canonicalize().unwrap_or(path.clone());
    let content = fs::read_to_string(session(directory.path(), WITHOUT_KEYBOARD, "")).unwrap();
    fs::write(&path, content.replace("[camera]", long)).unwrap();
    let path = path.to_str().unwrap();
    let shown = shown.display();
    let expected = format!(
        "Invalid configuration: {shown}: camera1.exposure_time_us must be shorter than the frame \
         period (8000.0 us) (got 8000.0 us)"
    );
    let diagnostic = json!({"field": "camera1.exposure_time_us", "actual": 8000.0, "unit": "us",
        "exclusive_maximum": 8000.0});

    let output = recorder(&["check", "--config", path, "--json"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(text(&output.stderr), format!("{expected}\n"));
    let document = json_of(&output.stdout);
    assert_eq!(document["code"], "invalid_configuration");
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
    assert!(output.stdout.is_empty());
    assert_eq!(text(&output.stderr), format!("{expected}\n"));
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
        recorder(&["list", "-h", "-h"]).stdout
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

/// Remove this test when the commands can use cameras.
#[test]
fn commands_without_their_work_fail_and_say_so() {
    let directory = tempfile::tempdir().unwrap();
    let path = session(directory.path(), WITHOUT_KEYBOARD, "");
    let reason = "Hardware discovery failed: this version cannot use cameras yet\n";
    for arguments in [
        &["list"][..],
        &["check", "--config", &path],
        &["record", "--config", &path],
    ] {
        let output = recorder(arguments);
        assert_eq!(output.status.code(), Some(3));
        assert!(output.stdout.is_empty());
        assert_eq!(text(&output.stderr), reason);
    }
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);

    let output = recorder(&["inspect", "a.h5", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let message = "cam-recorder: a.h5: this version cannot read recordings yet";
    assert_eq!(text(&output.stderr), format!("{message}\n"));
    let document = json_of(&output.stdout);
    assert_eq!(document["code"], "inspection_failed");
    assert_eq!(document["error"]["message"], message);
}

#[test]
fn an_update_says_that_it_has_no_source_and_changes_nothing() {
    for arguments in [&["self", "update"][..], &["update"]] {
        let output = recorder(arguments);
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let errors = text(&output.stderr);
        assert!(errors.starts_with("cam-recorder self update: there is no release source yet"));
    }
}

/// Lets bash complete the last of `words` with the code that the program prints.
fn completed(directory: &Path, words: &[&str]) -> Vec<String> {
    const SCRIPT: &str = r#"
        source <("$RECORDER" self completion bash)
        COMP_WORDS=("$@")
        COMP_CWORD=$(($# - 1))
        registered=$(complete -p "$1")
        registered=${registered#*-F }
        ${registered%% *} "$1" "${COMP_WORDS[COMP_CWORD]}" "${COMP_WORDS[COMP_CWORD-1]}"
        printf '%s\n' "${COMPREPLY[@]}"
    "#;
    let output = Command::new("bash")
        .args(["--norc", "-c", SCRIPT, "bash"])
        .args(words)
        .env("RECORDER", env!("CARGO_BIN_EXE_cam-recorder"))
        .current_dir(directory)
        .output()
        .unwrap();
    assert_eq!(text(&output.stderr), "");
    let mut replies: Vec<_> = text(&output.stdout).lines().map(str::to_owned).collect();
    replies.retain(|reply| !reply.is_empty());
    replies
}

#[test]
fn bash_completes_commands_options_values_and_paths() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("synthetic.toml"), "").unwrap();
    let completed = |words: &[&str]| completed(directory.path(), words);
    assert_eq!(completed(&["cam-recorder", "rec"]), ["record"]);
    assert_eq!(completed(&["cam-recorder", "record", "--j"]), ["--json"]);
    assert_eq!(
        completed(&["cam-recorder", "list", "--color", "al"]),
        ["always"]
    );
    assert_eq!(
        completed(&["cam-recorder", "check", "--config", "syn"]),
        ["synthetic.toml"]
    );
    let shells = completed(&["cam-recorder", "self", "completion", ""]);
    for shell in ["bash", "zsh", "fish", "powershell"] {
        assert!(shells.iter().any(|reply| reply == shell), "{shells:?}");
        let code = recorder(&["self", "completion", shell]);
        assert!(code.status.success());
        assert!(text(&code.stdout).contains("effective-toml"));
    }
}
