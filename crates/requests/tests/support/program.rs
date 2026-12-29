//! The programs that the emulator runs: a recorder that only takes requests, and a
//! shell that can suspend it.

use std::{
    error::Error,
    fs::File,
    io::{self, Write},
    os::{fd::AsFd, unix::process::CommandExt},
    process::{Command, exit},
    ptr,
    sync::mpsc::Receiver,
    thread,
    time::{Duration, Instant},
};

use cam_recorder_config::{DeclaredSession, KeyboardBinding};
use cam_recorder_requests::{
    Input, Keyboard, MonotonicNanos, RecordingRequest, Step, StopCause, StopSignals,
};
use rustix::{
    fs::{Mode, OFlags, open},
    process::{
        Pid, Resource, Rlimit, Signal, WaitOptions, getpid, kill_process_group, setpgid, setrlimit,
        waitpid,
    },
    termios::{
        LocalModes, OptionalActions, OutputModes, SpecialCodeIndex, tcgetattr, tcsetattr, tcsetpgrp,
    },
};

/// The variable that names the program to run.
pub const PROGRAM: &str = "CAM_RECORDER_TEST_PROGRAM";

/// How late a terminal is that answers slowly. The program checks the time of keys that
/// were typed meanwhile.
pub const ANSWER_DELAY: Duration = Duration::from_millis(200);

/// Marks the lines that are for the test.
pub const REPORT: &str = "@@ ";

fn report(text: impl std::fmt::Display) {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "\n{REPORT}{text}").unwrap();
    stdout.flush().unwrap();
}

/// Does nothing unless the emulator started this process.
pub fn run() {
    let Ok(program) = std::env::var(PROGRAM) else {
        return;
    };
    // 1 also keeps the kernel from starting a crash reporter, which 0 does not.
    let no_core_file = Rlimit {
        current: Some(1),
        maximum: Some(1),
    };
    setrlimit(Resource::Core, no_core_file).unwrap();
    match program.split_once(' ') {
        Some(("shell", recorder)) => shell(recorder, true),
        Some(("shell-in-background", recorder)) => shell(recorder, false),
        _ if program == "sessions" => {
            sessions();
            exit(0);
        }
        _ => match record(&program) {
            Ok(()) => exit(0),
            Err(error) => {
                report(error);
                exit(2);
            }
        },
    }
}

fn binding(text: &str) -> KeyboardBinding {
    let session = format!(
        r#"
        schema_version = 2
        [hardware]
        board_serial = "board-7"
        frame_rate_hz = 100
        pulse_width_us = 10
        [camera]
        roi = [0, 0, 640, 480]
        [camera1]
        hardware_id = "cam-left"
        [camera2]
        hardware_id = "cam-right"
        [recording]
        directory = "/srv/recordings"
        pre_trigger_frames = 1
        post_trigger_frames = 1
        keyboard_binding = "{text}"
        "#
    );
    let session = DeclaredSession::parse(session.as_bytes()).unwrap();
    session.settings().recording.keyboard_binding.clone()
}

/// Takes inputs until it is asked to stop. `reaction` is what the first request does.
fn record(reaction: &str) -> Result<(), Box<dyn Error>> {
    if reaction == "nohup" {
        // SAFETY: Ignoring a signal has no requirements.
        unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
    }
    if reaction == "own handlers" {
        extern "C" fn nothing(_signal: libc::c_int) {}
        for signal in [libc::SIGUSR1, libc::SIGSEGV] {
            // SAFETY: The function does nothing.
            unsafe { libc::signal(signal, nothing as *const () as libc::sighandler_t) };
        }
    }
    let started = MonotonicNanos::now();
    let (signals, inputs) = StopSignals::install()?;
    let chord = if reaction == "bound-to-z" {
        "Ctrl+Z"
    } else {
        "Ctrl+R"
    };
    if reaction == "reopen" {
        reopen(&signals)?;
    }
    let keyboard = Keyboard::open(io::stdin(), &binding(chord), &signals)?;
    let opened = MonotonicNanos::now();
    report("open");
    let mut react = Some(reaction);
    take(&inputs, started, |request| {
        match react.take() {
            Some("error") => return Err("the session failed".into()),
            Some("panic") => panic!("the session panicked"),
            Some("panic twice") => {
                let _second = PanicOnDrop;
                panic!("the session panicked");
            }
            Some("exit") => exit(7),
            Some("abort" | "abort with blocked signals") => std::process::abort(),
            Some("fault" | "fault with blocked signals") => fault(),
            Some("overflow") => println!("{}", overflow(1)),
            Some("other thread") => {
                thread::spawn(|| panic!("a writer panicked"))
                    .join()
                    .unwrap_err();
                report("other thread panicked");
            }
            Some("stall") => stall(),
            Some("chatter") => {
                thread::spawn(chatter);
            }
            Some("fork") => fork(),
            Some("typed early") => {
                let ahead = Duration::from_nanos(opened.0 - request.detected.0);
                report(format!("typed early: {}", ahead >= ANSWER_DELAY));
            }
            _ => {}
        }
        Ok(())
    })?;
    if !signals.is_stopping() {
        return Err("the stop was not noted".into());
    }
    let status = keyboard.status();
    let closed = keyboard.close();
    if status.detached() {
        report("keyboard detached");
    }
    match closed {
        Ok(()) => report("closed"),
        Err(error) => report(format!("not closed: {error}")),
    }
    if reaction == "slow end" {
        // The test sends each of the three signals once more, in no certain order.
        for _ in 0..3 {
            inputs.recv()?;
        }
        report("finished");
    }
    Ok(())
}

/// Whatever one session leaves must not reach the next.
fn sessions() {
    for _ in 0..200 {
        let (signals, inputs) = StopSignals::install().unwrap();
        // SAFETY: The signal has a handler.
        let terminate = || assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        let endless = || Step::start("endless", || thread::sleep(Duration::MAX)).unwrap();
        let step = Step::start("step", || 7).unwrap();
        assert_eq!(step.unless_stopped(&signals).unwrap(), 7);
        terminate();
        // Before anybody has read the input.
        assert!(signals.is_stopping());
        assert!(endless().unless_stopped(&signals).is_err());
        let Input::Stop(stop) = inputs.recv().unwrap() else {
            panic!("no stop");
        };
        assert_eq!(stop.cause, StopCause::Sigterm);
        // Nobody reads these.
        terminate();
        terminate();
        drop(signals);
        assert!(inputs.iter().all(|input| matches!(input, Input::Stop(_))));

        let (signals, inputs) = StopSignals::install().unwrap();
        thread::sleep(Duration::from_micros(200));
        assert!(!signals.is_stopping());
        drop(signals);
        assert_eq!(inputs.iter().count(), 0);
    }
    // SAFETY: The child ends without running anything that was registered for that.
    let child = unsafe {
        match libc::fork() {
            0 => libc::_exit(StopSignals::install().is_err().into()),
            child => Pid::from_raw(child).unwrap(),
        }
    };
    let (_, status) = waitpid(Some(child), WaitOptions::empty()).unwrap().unwrap();
    // It would never notice a signal.
    assert_eq!(status.exit_status(), Some(1));
    report("all sessions ended");
}

fn reopen(signals: &StopSignals) -> Result<(), Box<dyn Error>> {
    let files = || std::fs::read_dir("/proc/self/fd").unwrap().count();
    let before = files();
    let mut statuses = Vec::new();
    for _ in 0..3 {
        let open = || Keyboard::open(io::stdin(), &binding("Ctrl+R"), signals);
        let keyboard = open()?;
        assert!(open().is_err());
        statuses.push(keyboard.status());
        keyboard.close()?;
    }
    report(format!("further files: {}", files() - before));
    // Keeping the status readable must not keep the wake descriptor open.
    assert!(statuses.iter().all(|status| !status.detached()));
    Ok(())
}

fn take(
    inputs: &Receiver<Input>,
    started: MonotonicNanos,
    mut requested: impl FnMut(RecordingRequest) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    let check = |detected: MonotonicNanos| {
        assert!(started <= detected && detected <= MonotonicNanos::now());
    };
    loop {
        match inputs.recv()? {
            Input::Request(request) => {
                check(request.detected);
                report(format!("request from {:?}", request.source));
                requested(request)?;
            }
            Input::Stop(stop) => {
                check(stop.detected);
                report(format!("stop by {:?}", stop.cause));
                return Ok(());
            }
            Input::Failed(error) => return Err(error.into()),
        }
    }
}

struct PanicOnDrop;

impl Drop for PanicOnDrop {
    fn drop(&mut self) {
        panic!("a destructor panicked");
    }
}

fn fault() {
    // SAFETY: The page is not accessible, and the write ends the process. That is what
    // a fault in a C library looks like.
    unsafe {
        let page = libc::mmap(
            ptr::null_mut(),
            4096,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        );
        page.cast::<u8>().write_volatile(1);
    }
}

#[allow(unconditional_recursion)]
fn overflow(depth: u64) -> u64 {
    let used = std::hint::black_box([depth; 64]);
    overflow(depth + 1) + used[7]
}

/// Writes to the terminal until it takes nothing more.
fn stall() {
    let terminal = open(
        "/dev/tty",
        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .unwrap();
    let mut accepted = Instant::now();
    while accepted.elapsed() < Duration::from_millis(300) {
        match rustix::io::write(&terminal, &[b'.'; 512]) {
            Ok(_) => accepted = Instant::now(),
            Err(_) => thread::sleep(Duration::from_millis(1)),
        }
    }
    report("stalled");
}

/// Never stops writing to the terminal.
fn chatter() {
    let mut terminal = File::options().write(true).open("/dev/tty").unwrap();
    report("chattering");
    loop {
        terminal.write_all(&[b'.'; 512]).unwrap();
    }
}

/// A child process without a program of its own, as in some libraries. It gets a signal and
/// ends.
fn fork() {
    // SAFETY: The child only does that, which runs what was registered for the end.
    let child = unsafe {
        match libc::fork() {
            0 => {
                libc::raise(libc::SIGTERM);
                libc::exit(0)
            }
            child => Pid::from_raw(child).unwrap(),
        }
    };
    waitpid(Some(child), WaitOptions::empty()).unwrap();
    report("child ended");
}

/// Runs one job and obeys `fg` and `bg`, which it reads from the terminal.
fn shell(recorder: &str, in_foreground: bool) -> ! {
    let terminal = io::stdin();
    let normal = tcgetattr(&terminal).unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["program", "--exact", "--nocapture"])
        .env(PROGRAM, recorder);
    // SAFETY: The calls go directly to the kernel or may run in a signal handler, as a
    // new process requires.
    unsafe {
        command.pre_exec(move || {
            setpgid(None, None)?;
            if in_foreground {
                take_terminal(getpid(), libc::SIG_UNBLOCK);
            }
            Ok(())
        });
    }
    let job = Pid::from_child(&command.spawn().unwrap());
    report(format!("job {}", job.as_raw_nonzero()));

    loop {
        let (_, status) = waitpid(Some(job), WaitOptions::UNTRACED).unwrap().unwrap();
        take_terminal(getpid(), libc::SIG_BLOCK);
        if !status.stopped() {
            report(format!("job ended with {:?}", status.exit_status()));
            exit(0);
        }
        report("job stopped");
        let mut line = String::new();
        io::stdin().read_line(&mut line).unwrap();
        if line.trim() == "bg and read" {
            // Like a program that changes only what it needs.
            let mut reading = tcgetattr(&terminal).unwrap();
            reading.output_modes -= OutputModes::OPOST;
            reading.special_codes[SpecialCodeIndex::VINTR] = 0x18;
            tcsetattr(&terminal, OptionalActions::Now, &reading).unwrap();
        } else if line.trim() != "bg as it is" {
            // Shells set the terminal as a job expects it.
            tcsetattr(&terminal, OptionalActions::Now, &normal).unwrap();
        }
        if line.trim() == "bg and edit" {
            // Like a shell that edits a line, in a terminal that stops output from the
            // background.
            let mut editing = normal.clone();
            editing.local_modes -= LocalModes::ECHO | LocalModes::ICANON;
            editing.local_modes |= LocalModes::TOSTOP;
            tcsetattr(&terminal, OptionalActions::Now, &editing).unwrap();
        }
        if line.starts_with("bg") {
            kill_process_group(job, Signal::CONT).unwrap();
            report("job in background");
            line.clear();
            io::stdin().read_line(&mut line).unwrap();
            // Like bash, which does not tell a job that is running already.
            take_terminal(job, libc::SIG_BLOCK);
        } else {
            take_terminal(job, libc::SIG_BLOCK);
            kill_process_group(job, Signal::CONT).unwrap();
        }
    }
}

/// Makes `job` the foreground job, which may be asked from the background.
fn take_terminal(job: Pid, afterwards: libc::c_int) {
    // SAFETY: A zeroed set is made valid by `sigemptyset`.
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTTOU);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, ptr::null_mut());
        tcsetpgrp(io::stdin().as_fd(), job).unwrap();
        libc::pthread_sigmask(afterwards, &set, ptr::null_mut());
    }
}
