//! `record` and readers that are slow, gone or never there.

use super::*;
use std::{
    io::{BufRead, BufReader},
    os::unix::process::ExitStatusExt,
};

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
        let hidden = ["acknowledgement", "capture-complete", "writer-start"];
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
    assert!(errors.ends_with("\n2 more internal errors\n"));
    assert_eq!(
        lines(&output.stdout).pop().unwrap()["stderr_incomplete"],
        Value::Null
    );

    // Nobody can read about it then, so the last event says that something is missing.
    let mut command = command("worker-panics=1", &arguments);
    let output = command.stderr(full_disk()).output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    let last = lines(&output.stdout).pop().unwrap();
    assert_eq!(
        (&last["code"], &last["stderr_incomplete"]),
        (&json!("ok"), &json!(true))
    );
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

/// Loaded before the C library, this makes one kind of call wait forever, and
/// creates the file `$WAITING` as soon as that happens.
const STALLED_SYSTEM: &str = r#"
    #define _GNU_SOURCE
    #include <fcntl.h>
    #include <pthread.h>
    #include <errno.h>
    #include <sys/prctl.h>
    #include <pwd.h>
    #include <stdlib.h>
    #include <string.h>
    #include <sys/stat.h>
    #include <sys/syscall.h>
    #include <termios.h>
    #include <unistd.h>
    static void stall(void) {
        close(creat(getenv("WAITING"), 0600));
        for (;;) pause();
    }
    static int is_stalled(const char *what) {
        return !strcmp(getenv("STALLED"), what);
    }
    int pthread_setname_np(pthread_t thread, const char *name) {
        if (is_stalled(name)) stall();
        // Thread names can be truncated to 15 bytes.
        if (is_stalled("board check") && !strncmp(name, "check board ", 12)) stall();
        if (is_stalled("late status") && !strcmp(name, "status-output")) {
            close(creat(getenv("WAITING"), 0600));
            sleep(1);
        }
        return prctl(PR_SET_NAME, name);
    }
    static int path_contains(int file, const char *part);
    int fsync(int file) {
        char thread[16] = "";
        prctl(PR_GET_NAME, thread);
        if (!strcmp(thread, "writer-1")) {
            if (is_stalled("publish")) stall();
            if (is_stalled("wait for release")) {
                while (access(getenv("WAITING"), F_OK) != 0) usleep(1000);
            }
            if (is_stalled("second recording") && path_contains(file, "clip-0002")) {
                errno = EIO;
                return -1;
            }
        }
        if (is_stalled("create run") && !strcmp(thread, "new-run")) stall();
        if (is_stalled("save settings") && !strcmp(thread, "save-settings")) stall();
        return syscall(SYS_fsync, file);
    }
    static int path_contains(int file, const char *part) {
        char link[64] = "/proc/self/fd/", path[4096] = "", digits[12];
        int count = 0;
        do digits[count++] = '0' + file % 10; while (file /= 10);
        for (int end = strlen(link); count; ) link[end++] = digits[--count];
        readlink(link, path, sizeof path - 1);
        return strstr(path, part) != 0;
    }
    int open64(const char *path, int flags, ...) {
        const char *name = strrchr(path, '/');
        if (is_stalled("low task limit") && name) {
            if (!strcmp(name, "/pids.max"))
                return openat(AT_FDCWD, getenv("STALLED_PIDS_MAX"), flags, 0666);
            if (!strcmp(name, "/pids.current"))
                return openat(AT_FDCWD, getenv("WAITING"), flags, 0666);
        }
        if (is_stalled("low memory limit") && name) {
            if (!strcmp(path, "/proc/thread-self/cgroup"))
                return openat(AT_FDCWD, getenv("WAITING"), flags, 0666);
            if (!strcmp(path, "/proc/thread-self/mountinfo"))
                return openat(AT_FDCWD, getenv("GROUP_MOUNTS"), flags, 0666);
            if (!strcmp(path, "/sys/fs/cgroup/unified/slice/memory.max"))
                return openat(AT_FDCWD, getenv("SLICE_MAX"), flags, 0666);
            if (!strcmp(path, "/sys/fs/cgroup/unified/slice/memory.current"))
                return openat(AT_FDCWD, getenv("SLICE_CURRENT"), flags, 0666);
            if (!strcmp(name, "/memory.max") || !strcmp(name, "/memory.high"))
                return openat(AT_FDCWD, getenv("UNLIMITED"), flags, 0666);
        }
        if (is_stalled("memory after survey") && !strcmp(path, "/proc/meminfo")) {
            char thread[16] = "";
            prctl(PR_GET_NAME, thread);
            if (!strcmp(thread, "check-output"))
                return openat(AT_FDCWD, getenv("WAITING"), flags, 0666);
        }
        if (is_stalled("small memory") && !strcmp(path, "/proc/meminfo"))
            return openat(AT_FDCWD, getenv("WAITING"), flags, 0666);
        if (is_stalled("session file") && name && !strcmp(name, "/session.toml")) stall();
        return openat(AT_FDCWD, path, flags, 0666);
    }
    int getpwuid_r(uid_t user, struct passwd *entry, char *text, size_t size,
                   struct passwd **found) {
        if (is_stalled("user database")) stall();
        *found = 0;
        return 0;
    }
    int isatty(int file) {
        struct termios settings;
        if (is_stalled("terminal") && file == 0) stall();
        if (is_stalled("output terminal") && path_contains(file, "stalled-output")) stall();
        return tcgetattr(file, &settings) == 0;
    }
    int statx(int file, const char *path, int flags, unsigned mask, struct statx *found) {
        if (is_stalled("output") && !*path && path_contains(file, "stalled-output")) stall();
        return syscall(SYS_statx, file, path, flags, mask, found);
    }
"#;

/// Starts `record` with a part of the system that does not answer, and comes
/// back when the program waits for it.
struct Stalled {
    session: Session,
    library: PathBuf,
}

impl Stalled {
    fn new() -> Self {
        let session = Session::new();
        let library = stalled_library(&session);
        Self { session, library }
    }

    /// `ignored` is a signal that the program ignores from its start.
    fn start(&self, what: &str, ignored: &str, stdout: File, stderr: File) -> Child {
        let waiting = self.session.directory.path().join("waiting");
        let _ = fs::remove_file(&waiting);
        let mut preload = std::ffi::OsString::from("LD_PRELOAD=");
        preload.push(&self.library);
        let child = with_signals(ignored)
            .arg(preload)
            .args([PROGRAM, "record", "--json", "--config"])
            .arg(&self.session.config)
            .env("STALLED", what)
            .env("WAITING", &waiting)
            .env("SIMULATION", "")
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !waiting.exists() {
            assert!(started.elapsed() < Duration::from_secs(30), "{what}");
            thread::sleep(Duration::from_millis(2));
        }
        child
    }

    /// Runs `record` to its end without a home directory in the environment.
    fn run_without_home(&self, what: &str, config: &str) -> Output {
        command("", &["record", "--json", "--config", config])
            .env("LD_PRELOAD", &self.library)
            .env("STALLED", what)
            .env("WAITING", self.session.directory.path().join("waiting"))
            .env_remove("HOME")
            .output()
            .unwrap()
    }

    fn file(&self, name: &str) -> (PathBuf, File) {
        let path = self.session.directory.path().join(name);
        let file = File::create(&path).unwrap();
        (path, file)
    }
}

pub(super) fn stalled_library(session: &Session) -> PathBuf {
    let source = session.directory.path().join("stalled.c");
    let library = source.with_extension("so");
    fs::write(&source, STALLED_SYSTEM).unwrap();
    // Rust needs the same program to link this test.
    let built = Command::new("cc")
        .args(["-shared", "-fPIC", "-w", "-o"])
        .args([&library, &source])
        .status();
    assert!(built.unwrap().success());
    library
}

/// A disk or a terminal can keep a call waiting forever. A shell script that
/// starts the program with `&` also makes it ignore Ctrl+C.
#[test]
fn a_command_that_waits_for_the_system_can_be_ended() {
    let stalled = Stalled::new();
    let keyboard = |old: &str, new: &str| {
        let setting = |value| format!("keyboard_enabled = {value}");
        stalled.session.change(&setting(old), &setting(new));
    };
    let read = |path: &PathBuf| fs::read_to_string(path).unwrap();
    for (what, output, errors) in [
        ("session file", "output", "errors"),
        ("terminal", "output", "errors"),
        ("output", "stalled-output", "errors"),
        ("output terminal", "stalled-output", "errors"),
        ("output", "output", "stalled-output"),
    ] {
        // Only with the keyboard is stdin looked at.
        if what == "terminal" {
            keyboard("false", "true");
        }
        for (end, ignored) in [
            (Signal::INT, ""),
            (Signal::TERM, ""),
            (Signal::HUP, ""),
            (Signal::INT, "INT"),
        ] {
            let case = format!("{what} {errors} {end:?} {ignored}");
            let ((output, stdout), (errors, stderr)) = (stalled.file(output), stalled.file(errors));
            let child = stalled.start(what, ignored, stdout, stderr);
            signal(&child, end);
            assert_eq!(end_of(child).code(), Some(130), "{case}");
            assert!(!stalled.session.directory.path().join("recordings").exists());

            let is_stalled = |path: &PathBuf| path.ends_with("stalled-output");
            if is_stalled(&output) {
                let loss = "The output is not complete, nothing was shown: it does not answer\n";
                assert!(read(&errors).ends_with(loss), "{case}: {}", read(&errors));
            } else {
                let last = lines(read(&output).as_bytes()).pop().unwrap();
                let told = (&last["event"], &last["code"], &last["exit_code"]);
                assert_eq!(told, (&json!("error"), &json!("interrupted"), &json!(130)));
            }
            let is_told = read(&errors).contains("nterrupted");
            assert_eq!(is_told, !is_stalled(&errors), "{case}");
        }
        if what == "terminal" {
            keyboard("true", "false");
        }
    }
}

/// The arguments are read before the command can be ended, so they must not wait
/// for a directory service that knows the users.
#[test]
fn a_path_is_read_without_asking_for_the_user() {
    let stalled = Stalled::new();
    for (config, code) in [(&*stalled.session.config, 0), ("~/session.toml", 2)] {
        let output = stalled.run_without_home("user database", config);
        assert_eq!(output.status.code(), Some(code), "{config}: {output:?}");
        assert!(!stalled.session.directory.path().join("waiting").exists());
    }
}

/// `nohup` relies on it.
#[test]
fn a_hang_up_that_is_ignored_from_the_start_stays_ignored() {
    let stalled = Stalled::new();
    let (file, null) = (
        |name| stalled.file(name).1,
        File::create("/dev/null").unwrap(),
    );
    let mut child = stalled.start("session file", "HUP", file("output"), null);
    signal(&child, Signal::HUP);
    thread::sleep(Duration::from_millis(200));
    assert_eq!(child.try_wait().unwrap(), None);
    signal(&child, Signal::TERM);
    assert_eq!(end_of(child).code(), Some(130));
}

/// Without a handler for the signal, the first write would end the process.
#[test]
fn a_limit_for_the_size_of_a_log_ends_the_log_and_not_the_recording() {
    const SIZE: usize = 1024 * 1024;
    let (output, errors, both) = (r#">>"$LOG""#, r#"2>>"$LOG""#, r#">>"$LOG" 2>&1"#);
    for (redirection, left) in [
        (output, 0),
        (output, 1),
        (output, 2000),
        (errors, 0),
        (both, 0),
    ] {
        let session = Session::new();
        let arguments = ["record", "--json", "--config", &session.config];
        let written = vec![b'\n'; SIZE - left];
        let (output, log) = run_with_limit(&session, 2048, &written, redirection, &arguments);
        assert_eq!(output.status.code(), Some(0), "{redirection}: {output:?}");
        // The system takes a part of a line, and nothing comes after that.
        assert_eq!(log.len(), SIZE);
        let mut shown = log[SIZE - left..].split_inclusive(|&byte| byte == b'\n');
        let cut = shown.next_back().unwrap_or_default();
        assert_eq!(cut.is_empty(), left == 0);
        assert!(!cut.ends_with(b"\n") && serde_json::from_slice::<Value>(cut).is_err());
        for line in shown {
            serde_json::from_slice::<Value>(line).unwrap();
        }
        assert_eq!(session.recorded().0.len(), 3);
        if redirection.starts_with(">>") && !redirection.contains("2>") {
            let errors = text(&output.stderr);
            let loss = "The output is not complete, ";
            assert!(
                errors.contains(loss) && errors.contains(": File too large"),
                "{errors}"
            );
        }
    }
}

#[test]
fn a_limit_for_the_size_of_files_fails_a_session_like_a_full_disk() {
    let session = Session::new();
    let arguments = ["record", "--json", "--config", &session.config];
    let (output, _) = run_with_limit(&session, 1, &[], "", &arguments);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let last = lines(&output.stdout).pop().unwrap();
    assert_eq!(last["event"], "error");
    let message = last["message"].as_str().unwrap();
    assert!(
        message.contains("FileTooLarge") || message.contains("File too large"),
        "{message}"
    );
}

/// The simulated session ends like the real one, so that tests of the commands
/// cannot pass because it ignores a stop.
#[test]
fn a_stop_ends_a_session_between_two_recordings_and_is_its_reason() {
    for (end, reason) in [
        (Signal::INT, "ctrl-c"),
        (Signal::TERM, "sigterm"),
        (Signal::HUP, "sighup"),
    ] {
        let session = Session::new();
        let scenario = "segments=100000 pause-ms=1 until-stop";
        let child = start(scenario, &session)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        wait_for_all(&session, "writer-complete", 2);
        signal(&child, end);
        assert_eq!(end_of(child).code(), Some(0));
        let (recordings, ..) = session.recorded();
        assert!(recordings.len() >= 2 && recordings.len() < 100_000);
        let log = fs::read(session.run_directory().join("runtime.jsonl")).unwrap();
        let events = lines(&log);
        let mut stops = events
            .iter()
            .filter(|event| event["event"] == "shutdown-requested");
        assert_eq!(stops.next().unwrap()["reason"], reason);
    }
}

#[test]
fn the_events_have_the_settings_of_the_session() {
    let session = Session::with("recordings", 3);
    let edge = "front_gpio_enabled = true\nfront_gpio_active_edge = \"falling\"";
    session.change("front_gpio_enabled = true", edge);
    let arguments = ["record", "--config", &session.config, "--json"];
    let events = lines(&run("", &arguments).stdout);
    let named = |name: &str| events.iter().find(|event| event["event"] == name).unwrap();
    assert_eq!(named("startup")["recording_capacity"], 3);
    let request = named("request");
    let facts = ["source", "configured_input", "recording_capacity"].map(|key| &request[key]);
    assert_eq!(facts, [&json!("front-gpi0"), &json!("falling"), &json!(3)]);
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
        wait_for_all(&session, "writer-complete", 3);
        signal(&child, Signal::INT);
        wait_for(&session, "shutdown-complete");
        // The program now waits for its reader for a quarter of a second.
        thread::sleep(Duration::from_millis(50));
        signal(&child, repeated);
        assert_eq!(end_of(child).code(), Some(1), "{repeated:?}");
        assert_eq!(session.recorded().0.len(), 3);
    }
}

/// A client can end the program as soon as it has read the last event, which names
/// the exit code.
#[test]
fn a_stop_after_the_last_event_does_not_change_the_exit_code() {
    for (scenario, code) in [("", 0), ("last-invalid", 1), ("interrupted", 130)] {
        for end in [Signal::INT, Signal::TERM, Signal::HUP] {
            let session = Session::new();
            let (output, stdout) = pipe().unwrap();
            let child = start(&format!("{scenario} late-end-ms=300"), &session)
                .stdout(stdout)
                .spawn()
                .unwrap();
            let mut events = BufReader::new(output).lines().map(Result::unwrap);
            let last = events.find(|line| line.contains("\"exit_code\""));
            let last: Value = serde_json::from_str(&last.unwrap()).unwrap();
            assert_eq!(last["exit_code"], code);
            // By then the command has returned.
            thread::sleep(Duration::from_millis(100));
            signal(&child, end);
            assert_eq!(end_of(child).code(), Some(code), "{scenario} {end:?}");
        }
    }
}

#[test]
fn a_program_that_hangs_at_its_end_needs_no_signal() {
    let session = Session::new();
    let child = start("last-invalid late-end-ms=600000", &session)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    assert_eq!(end_of(child).code(), Some(1));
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
