use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Output, Stdio},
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
    let version = concat!("cam-recorder-viewer ", env!("CARGO_PKG_VERSION"));
    let expected = format!("{version}\ncommit {}\n", "0".repeat(40));
    assert_eq!(text(&output.stdout), expected);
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

#[test]
fn an_update_needs_an_installation() {
    let home = tempfile::tempdir().unwrap();
    let expected = if cfg!(target_os = "linux") {
        "no version is installed in "
    } else {
        "Replace its file with the one of the new release"
    };
    for arguments in [
        &["self", "update"][..],
        &["update", "--check"],
        &["self", "repair"],
    ] {
        let mut command = command(arguments);
        command.env("HOME", home.path()).env_remove("XDG_DATA_HOME");
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{arguments:?}");
        assert!(output.stdout.is_empty());
        let errors = text(&output.stderr);
        assert!(
            errors.starts_with("cam-recorder-viewer self: error: "),
            "{errors}"
        );
        assert!(errors.contains(expected), "{errors}");
        assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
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

/// A viewer that serves until the test ends.
struct Serving {
    process: Child,
    port: u16,
}

impl Serving {
    fn start(args: &[&str]) -> Self {
        Self::of_command(command(args).arg("--no-browser"))
    }

    fn of_command(command: &mut Command) -> Self {
        let mut process = command.stdout(Stdio::piped()).spawn().unwrap();
        let mut line = String::new();
        let output = process.stdout.take().unwrap();
        BufReader::new(output).read_line(&mut line).unwrap();
        let port = line.strip_prefix("http://127.0.0.1:").unwrap();
        let port = port.trim_end().strip_suffix('/').unwrap().parse().unwrap();
        Self { process, port }
    }

    #[cfg(unix)]
    fn signal(&self, name: &str) {
        let id = self.process.id().to_string();
        let mut kill = Command::new("kill");
        assert!(kill.args(["-s", name, &id]).status().unwrap().success());
    }

    fn request(&self, line: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        let request = format!("{line} HTTP/1.1\r\nHost: localhost:{}\r\n\r\n", self.port);
        stream.write_all(request.as_bytes()).unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).unwrap();
        String::from_utf8_lossy(&answer).into_owned()
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[test]
fn recordings_are_served_at_the_printed_address() {
    let serving = Serving::start(&[&recording("missing.h5"), &recording("valid.h5")]);
    let list = serving.request("GET /api/collection");
    assert!(list.starts_with("HTTP/1.1 200 "), "{list}");
    assert!(list.contains("\"label\":\"missing.h5\"") && list.contains("valid.h5"));
    let described = serving.request("GET /api/recording");
    assert!(described.contains("\"label\":\"valid.h5\""), "{described}");
    // There is no log beside it, so nothing is paired without being asked.
    assert!(described.contains("runtime.jsonl"), "{described}");
    assert!(serving.request("GET /other").starts_with("HTTP/1.1 404 "));
    let page = serving.request("GET /");
    assert!(page.contains("Content-Type: text/html"), "{page}");
    assert!(page.contains("<title>Player</title>"), "{page}");
}

/// The desktop has a program that opens addresses, here one that notes them.
#[cfg(unix)]
#[test]
fn the_browser_is_opened_only_if_it_is_wanted_and_there_is_a_desktop() {
    use std::{
        os::unix::fs::PermissionsExt,
        time::{Duration, Instant},
    };
    let directory = tempfile::tempdir().unwrap();
    let opened = directory.path().join("opened");
    for name in ["xdg-open", "open"] {
        let program = directory.path().join(name);
        let text = format!(
            "#!/bin/sh\necho \"$1\" >'{0}.new'\nmv '{0}.new' '{0}'\n",
            opened.display()
        );
        std::fs::write(&program, text).unwrap();
        std::fs::set_permissions(&program, PermissionsExt::from_mode(0o755)).unwrap();
    }
    let path = format!("{}:/usr/bin:/bin", directory.path().display());
    let start = |args: &[&str], display: &str| {
        let mut command = command(args);
        command
            .env("PATH", &path)
            .env("DISPLAY", display)
            .env_remove("WAYLAND_DISPLAY");
        Serving::of_command(&mut command)
    };
    let file = recording("valid.h5");
    let quiet = start(&[&file, "--no-browser"], ":0");
    let without_desktop = cfg!(target_os = "linux").then(|| start(&[&file], ""));
    // Both had the same time to do something wrong as this one needs.
    let serving = start(&[&file], ":0");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !opened.exists() {
        assert!(Instant::now() < deadline, "nothing was opened");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(200));
    let expected = format!("http://127.0.0.1:{}/\n", serving.port);
    assert_eq!(std::fs::read_to_string(&opened).unwrap(), expected);
    drop((quiet, without_desktop));
}

#[test]
fn an_empty_directory_is_served_only_if_recordings_are_awaited() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_str().unwrap();
    let output = viewer(&["--directory", path]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let expected = "cam-recorder-viewer: no completed HDF5 recordings found\n";
    assert_eq!(text(&output.stderr), expected);

    // The last one of a repeated option counts.
    let serving = Serving::start(&[
        "--port=7",
        "--port=0",
        "--directory=a",
        "--directory",
        path,
        "--watch",
        "--watch",
    ]);
    assert!(
        serving
            .request("GET /api/recording")
            .ends_with("\r\n\r\nnull")
    );
}

#[test]
fn a_port_in_use_is_named() {
    let taken = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = taken.local_addr().unwrap().port().to_string();
    let output = viewer(&[&recording("valid.h5"), "--port", &port]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(text(&output.stderr).contains(&format!("port {port}: ")));
}

#[cfg(unix)]
#[test]
fn being_stopped_is_a_normal_end() {
    for signal in ["INT", "TERM", "HUP"] {
        let mut serving = Serving::start(&[&recording("valid.h5")]);
        serving.signal(signal);
        assert_eq!(serving.process.wait().unwrap().code(), Some(0), "{signal}");
    }
}

/// As with `nohup`, which is how a viewer outlives its terminal.
#[cfg(unix)]
#[test]
fn a_viewer_that_ignores_the_end_of_its_terminal_stays() {
    let mut command = Command::new("sh");
    command.args(["-c", r#"trap "" HUP && exec "$0" "$@""#]);
    command.args([
        env!("CARGO_BIN_EXE_cam-recorder-viewer"),
        &recording("valid.h5"),
    ]);
    let mut serving = Serving::of_command(command.arg("--no-browser"));
    serving.signal("HUP");
    // A signal that ends the process needs a moment.
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(serving.process.try_wait().unwrap(), None);
    let list = serving.request("GET /api/collection");
    assert!(list.starts_with("HTTP/1.1 200 "), "{list}");
}

#[test]
fn abbreviated_json_reports_inspect_usage_in_json() {
    let output = viewer(&["inspect", "--j", "--color=always"]);
    assert_eq!(output.status.code(), Some(2));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["code"], "usage_error");
    assert!(!output.stderr.contains(&0x1b));
    refused(&["inspect", "--j", "--effective-toml", "file.h5"]);
    refused(&["--directory", "inspect", "--j"]);
}
