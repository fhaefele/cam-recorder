//! The commands with invented cameras, in a process of their own with real
//! pipes, files and terminals.

mod cameras;
#[path = "../../../playback/tests/player/chromium.rs"]
#[allow(dead_code, reason = "the tests of the Player use the rest")]
mod chromium;
mod record;
mod reports;
mod terminal;

use cam_recorder_events::{LogReader, RecordingSummary, SessionEnd};
use rustix::{
    fs::{Mode, OFlags, open},
    process::{Pid, Signal, kill_process},
    pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
    termios::{Action, Winsize, tcflow, tcgetattr, tcsetwinsize},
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

    /// Changes the settings before the program reads them.
    fn change(&self, old: &str, new: &str) {
        let settings = fs::read_to_string(&self.config).unwrap();
        assert!(settings.contains(old));
        fs::write(&self.config, settings.replace(old, new)).unwrap();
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

/// Runs a command in a shell with a limit for the size of files, in units of 512
/// bytes. Its output can continue the file `$LOG`, which is returned.
fn run_with_limit(
    session: &Session,
    blocks: u64,
    written: &[u8],
    redirection: &str,
    arguments: &[&str],
) -> (Output, Vec<u8>) {
    let log = session.directory.path().join("service.log");
    fs::write(&log, written).unwrap();
    let script = format!("ulimit -f {blocks}; exec \"$@\" {redirection}");
    let output = Command::new("sh")
        .args(["-c", &script, "sh", PROGRAM])
        .args(arguments)
        .env("SIMULATION", "segments=3")
        .env("LOG", &log)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (output, fs::read(&log).unwrap())
}

/// A pipe that holds one page and is full already.
fn full_pipe() -> (PipeReader, PipeWriter) {
    let (reader, mut writer) = pipe().unwrap();
    rustix::pipe::fcntl_setpipe_size(&writer, PIPE_BUF).unwrap();
    writer.write_all(&[b'z'; PIPE_BUF]).unwrap();
    (reader, writer)
}

/// Waits until the session log has the event.
fn wait_for(session: &Session, event: &str) {
    wait_for_all(session, event, 1);
}

/// Waits until the session log has so many of these events.
fn wait_for_all(session: &Session, event: &str, count: usize) {
    let started = Instant::now();
    loop {
        let recordings = session.directory.path().join("recordings");
        let run = fs::read_dir(recordings)
            .ok()
            .and_then(|mut runs| runs.next());
        let log = run.map(|run| run.unwrap().path().join("runtime.jsonl"));
        let log = log.and_then(|log| fs::read_to_string(log).ok());
        let event = format!("\"event\":\"{event}\"");
        if log.is_some_and(|log| log.matches(&event).count() >= count) {
            return;
        }
        assert!(started.elapsed() < Duration::from_secs(30), "no {event}");
        thread::sleep(Duration::from_millis(2));
    }
}

/// Give the child its own signal settings even when the tests run under nohup.
/// `env` keeps the process, so signals still reach the program directly.
fn with_signals(ignored: &str) -> Command {
    let mut command = Command::new("env");
    command.arg("--default-signal=HUP");
    if !ignored.is_empty() {
        command.arg(format!("--ignore-signal={ignored}"));
    }
    command
}

fn start(scenario: &str, session: &Session) -> Command {
    let mut command = with_signals("");
    command
        .args([PROGRAM, "record", "--config", &session.config, "--json"])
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
            child.wait().unwrap();
            panic!("it hangs");
        }
        thread::sleep(Duration::from_millis(2));
    }
}

fn signal(child: &Child, signal: Signal) {
    kill_process(Pid::from_child(child), signal).unwrap();
}
