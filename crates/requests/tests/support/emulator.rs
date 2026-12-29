use std::{
    fs::File,
    io::{ErrorKind, Read},
    os::{
        fd::{AsFd, OwnedFd},
        unix::process::{CommandExt, ExitStatusExt},
    },
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

use rustix::{
    event::{PollFd, PollFlags, poll},
    fs::{Mode, OFlags, fcntl_setfl, open},
    process::{
        Pid, PidfdFlags, Signal, ioctl_tiocsctty, kill_process, pidfd_open, pidfd_send_signal,
        setsid,
    },
    pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
    termios::{
        InputModes, LocalModes, OptionalActions, OutputModes, SpecialCodeIndex, Termios, tcgetattr,
        tcsetattr,
    },
};

use super::program::{PROGRAM, REPORT};

/// Only reached if something is wrong.
const PATIENCE: Duration = Duration::from_secs(60);

/// A shell's foreground job can outlive the shell and the test itself.
pub struct Job(OwnedFd);

impl Job {
    pub fn terminate(&self) {
        pidfd_send_signal(&self.0, Signal::TERM).unwrap();
    }

    pub fn wait_for_end(&self) {
        let timeout = PATIENCE.try_into().unwrap();
        let mut job = [PollFd::new(&self.0, PollFlags::IN)];
        assert_eq!(poll(&mut job, Some(&timeout)).unwrap(), 1);
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // Even on a failed assertion, never leave an orphan waiting for input.
        let _ = pidfd_send_signal(&self.0, Signal::KILL);
    }
}

/// How the emulator answers questions about the keyboard protocol.
#[derive(Clone, Copy, PartialEq)]
pub enum Protocol {
    Complete,
    /// Without the key of the base layout.
    WithoutLayouts,
    WithoutReleases,
    Unknown,
    /// Answers nothing at all.
    Silent,
}

/// The terminal emulator and the program in it.
pub struct Emulator {
    screen: Option<File>,
    /// Keeps the settings readable after the program has ended.
    program_side: Option<OwnedFd>,
    before: Termios,
    protocol: Protocol,
    /// The active features of the protocol.
    pub features: u32,
    pub marks_pastes: bool,
    normal: (u32, bool),
    /// Typed right before the first answer, the second and so on.
    pub typed_before_answers: Vec<&'static str>,
    pub answer_delay: Duration,
    output: Vec<u8>,
    child: Child,
    reports: File,
    unread: Vec<u8>,
    pub reported: Vec<String>,
    /// How many of them a test has waited for.
    awaited: usize,
}

impl Emulator {
    pub fn start(program: &str, protocol: Protocol) -> Self {
        Self::start_in(program, protocol, 0, false)
    }

    /// Starts `program` in a terminal that other programs have used before.
    pub fn start_in(program: &str, protocol: Protocol, features: u32, marks_pastes: bool) -> Self {
        let screen =
            openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC).unwrap();
        grantpt(&screen).unwrap();
        unlockpt(&screen).unwrap();
        let program_side = open(
            ptsname(&screen, Vec::new()).unwrap(),
            OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        fcntl_setfl(&screen, OFlags::NONBLOCK).unwrap();
        let mut before = tcgetattr(&program_side).unwrap();
        // Another program may have left this on. It turns 0x83 into Ctrl+C.
        before.input_modes |= InputModes::ISTRIP;
        // Differs from what the recorder sets.
        before.special_codes[SpecialCodeIndex::VMIN] = 4;
        before.special_codes[SpecialCodeIndex::VTIME] = 3;
        tcsetattr(&program_side, OptionalActions::Now, &before).unwrap();

        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["program", "--exact", "--nocapture"])
            .env(PROGRAM, program)
            .stdin(program_side.try_clone().unwrap())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let has_terminal = program != "other session";
        let blocks_signals = program.ends_with("blocked signals");
        // SAFETY: The calls may run in a signal handler, as a new process requires.
        unsafe {
            command.pre_exec(move || {
                if blocks_signals {
                    let mut all = std::mem::zeroed();
                    libc::sigfillset(&mut all);
                    libc::sigprocmask(libc::SIG_SETMASK, &all, std::ptr::null_mut());
                }
                // A script that runs the tests in the background turns these off.
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                libc::signal(libc::SIGQUIT, libc::SIG_DFL);
                libc::signal(libc::SIGHUP, libc::SIG_DFL);
                setsid()?;
                if has_terminal {
                    ioctl_tiocsctty(std::io::stdin().as_fd())?;
                }
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        let reports: OwnedFd = child.stdout.take().unwrap().into();
        fcntl_setfl(&reports, OFlags::NONBLOCK).unwrap();
        Self {
            screen: Some(screen.into()),
            before,
            program_side: Some(program_side),
            protocol,
            normal: (features, marks_pastes),
            features,
            marks_pastes,
            typed_before_answers: Vec::new(),
            answer_delay: Duration::ZERO,
            output: Vec::new(),
            child,
            reports: reports.into(),
            unread: Vec::new(),
            reported: Vec::new(),
            awaited: 0,
        }
    }

    pub fn press(&self, keys: &str) {
        let written = rustix::io::write(self.screen.as_ref().unwrap(), keys.as_bytes());
        assert_eq!(written, Ok(keys.len()));
    }

    pub fn signal(&self, signal: Signal) {
        kill_process(Pid::from_child(&self.child), signal).unwrap();
    }

    /// Closes the window.
    pub fn close(&mut self) {
        self.program_side = None;
        self.screen = None;
    }

    /// Wait until the reader has noticed the hangup before sending a stop.
    pub fn close_and_wait_for_keyboard(&mut self) {
        let tasks = format!("/proc/{}/task", self.child.id());
        let start = Instant::now();
        let keyboard = loop {
            let mut threads = std::fs::read_dir(&tasks)
                .unwrap()
                .map(|task| task.unwrap().path());
            if let Some(path) = threads.find(|path| {
                std::fs::read_to_string(path.join("comm")).is_ok_and(|name| name == "keyboard\n")
            }) {
                break path;
            }
            assert!(start.elapsed() < PATIENCE, "no keyboard thread");
            self.exchange();
        };
        self.close();
        while keyboard.exists() {
            assert!(start.elapsed() < PATIENCE, "keyboard still running");
            self.exchange();
        }
    }

    pub fn signal_job(&mut self, signal: Signal) {
        // The job may have reported something before the shell.
        self.wait_until("job", |this| this.job().is_some());
        kill_process(self.job().unwrap(), signal).unwrap();
    }

    pub fn kill_shell(&mut self) -> Job {
        self.wait_until("job", |this| this.job().is_some());
        let job = Job(pidfd_open(self.job().unwrap(), PidfdFlags::empty()).unwrap());
        self.signal(Signal::KILL);
        assert_eq!(ended_by(self.wait_for_end()), Some(Signal::KILL));
        job
    }

    fn job(&self) -> Option<Pid> {
        let number = |report: &String| report.strip_prefix("job ")?.parse().ok();
        Pid::from_raw(self.reported.iter().find_map(number)?)
    }

    /// Waits for a report that comes after the last one that was waited for.
    pub fn wait_for(&mut self, report: &str) {
        self.wait_until(report, |this| this.position(report).is_some());
        self.awaited = self.position(report).unwrap() + 1;
    }

    fn position(&self, report: &str) -> Option<usize> {
        let mut new = self.reported[self.awaited..].iter();
        new.position(|other| other == report)
            .map(|position| self.awaited + position)
    }

    pub fn wait_for_key_mode(&mut self) {
        self.wait_until("key mode", |this| {
            this.features & 0b11 == 0b11 && this.marks_pastes && this.is_changed()
        });
    }

    /// Types something that means nothing all the time.
    pub fn wait_for_key_mode_while_typing(&mut self) {
        let start = Instant::now();
        while self.features & 0b11 != 0b11 {
            assert!(start.elapsed() < PATIENCE, "no key mode");
            self.press("x");
            self.exchange();
        }
    }

    pub fn wait_for_features(&mut self, features: u32) {
        self.wait_until("change of features", |this| this.features == features);
    }

    /// Lines with echo and Ctrl+C, as a shell without an editor of its own needs them.
    pub fn wait_for_line_mode(&mut self) {
        self.wait_until("line mode", |this| {
            let settings = tcgetattr(this.program_side.as_ref().unwrap()).unwrap();
            let needed = LocalModes::ECHO | LocalModes::ICANON | LocalModes::ISIG;
            settings.local_modes.contains(needed)
        });
    }

    pub fn interrupt_character(&self) -> u8 {
        let settings = tcgetattr(self.program_side.as_ref().unwrap()).unwrap();
        settings.special_codes[SpecialCodeIndex::VINTR]
    }

    pub fn wait_for_changed_settings(&mut self) {
        self.wait_until("changed settings", Self::is_changed);
    }

    pub fn wait_for_normal_mode(&mut self) {
        self.wait_until("normal mode", |this| {
            (this.features, this.marks_pastes) == this.normal && !this.is_changed()
        });
    }

    pub fn wait_for_end(&mut self) -> ExitStatus {
        let start = Instant::now();
        while start.elapsed() < PATIENCE {
            self.exchange();
            if let Some(status) = self.child.try_wait().unwrap() {
                self.read_reports();
                return status;
            }
        }
        panic!("the program did not end: {:?}", self.reported);
    }

    /// Waits for the end without reading what the program writes to the terminal.
    pub fn wait_for_end_without_reading(&mut self) -> ExitStatus {
        let status = self.child.wait().unwrap();
        self.read_reports();
        status
    }

    pub fn wait_without_reading(&mut self, report: &str) {
        let start = Instant::now();
        while self.position(report).is_none() {
            assert!(start.elapsed() < PATIENCE, "{:?}", self.reported);
            std::thread::sleep(Duration::from_millis(1));
            self.read_reports();
        }
        self.awaited = self.position(report).unwrap() + 1;
    }

    fn wait_until(&mut self, what: &str, condition: impl Fn(&Self) -> bool) {
        let start = Instant::now();
        while !condition(self) {
            assert!(
                start.elapsed() < PATIENCE,
                "no {what}: {:?}, features {:?}, pastes {}, settings changed: {}",
                self.reported,
                self.features,
                self.marks_pastes,
                self.is_changed()
            );
            self.exchange();
        }
    }

    pub fn reset_settings(&self) {
        let terminal = self.program_side.as_ref().unwrap();
        tcsetattr(terminal, OptionalActions::Now, &self.before).unwrap();
    }

    /// Lets programs read only if `count` bytes have arrived.
    pub fn read_in_blocks(&self, count: u8) {
        let terminal = self.program_side.as_ref().unwrap();
        let mut settings = tcgetattr(terminal).unwrap();
        settings.special_codes[SpecialCodeIndex::VMIN] = count;
        tcsetattr(terminal, OptionalActions::Now, &settings).unwrap();
    }

    pub fn stop_processing_output(&self) {
        let terminal = self.program_side.as_ref().unwrap();
        let mut settings = tcgetattr(terminal).unwrap();
        settings.output_modes -= OutputModes::OPOST;
        tcsetattr(terminal, OptionalActions::Now, &settings).unwrap();
    }

    pub fn processes_output(&self) -> bool {
        let settings = tcgetattr(self.program_side.as_ref().unwrap()).unwrap();
        settings.output_modes.contains(OutputModes::OPOST)
    }

    /// Whether the settings of the kernel for this terminal differ from the start.
    pub fn is_changed(&self) -> bool {
        let now = tcgetattr(self.program_side.as_ref().unwrap()).unwrap();
        format!("{now:?}") != format!("{:?}", self.before)
    }

    /// Reads what the program writes and answers it.
    fn exchange(&mut self) {
        self.read_reports();
        let Some(screen) = &mut self.screen else {
            std::thread::sleep(Duration::from_millis(1));
            return;
        };
        let timeout = Duration::from_millis(10).try_into().unwrap();
        poll(&mut [PollFd::new(screen, PollFlags::IN)], Some(&timeout)).unwrap();
        let mut buffer = [0; 4096];
        match screen.read(&mut buffer) {
            Ok(length) => self.output.extend(&buffer[..length]),
            Err(error) => assert_eq!(error.kind(), ErrorKind::WouldBlock),
        }
        while let Some(sequence) = self.next_sequence() {
            self.obey(&sequence);
        }
        // Only a sequence that is not complete is still needed.
        let rest = self.output.iter().rposition(|&byte| byte == b'\x1b');
        self.output.drain(..rest.unwrap_or(self.output.len()));
    }

    fn next_sequence(&mut self) -> Option<String> {
        let start = self.output.windows(2).position(|pair| pair == b"\x1b[")? + 2;
        let length = self.output[start..]
            .iter()
            .position(|byte| (0x40..0x7f).contains(byte))?;
        let sequence = self.output[start..=start + length].to_vec();
        self.output.drain(..=start + length);
        Some(String::from_utf8(sequence).unwrap())
    }

    fn obey(&mut self, sequence: &str) {
        let supported = match self.protocol {
            Protocol::Complete => Some(0b111),
            Protocol::WithoutLayouts => Some(0b011),
            Protocol::WithoutReleases => Some(0b001),
            Protocol::Unknown => None,
            Protocol::Silent => return,
        };
        let new_features = || {
            sequence
                .strip_prefix('=')?
                .strip_suffix('u')?
                .parse::<u32>()
                .ok()
        };
        match sequence {
            "c" => {
                let typed = match self.typed_before_answers.is_empty() {
                    true => "",
                    false => self.typed_before_answers.remove(0),
                };
                std::thread::sleep(self.answer_delay);
                self.press(&format!("{typed}\x1b[?62;4c"));
            }
            "?2004$p" => self.press(if self.marks_pastes {
                "\x1b[?2004;1$y"
            } else {
                "\x1b[?2004;2$y"
            }),
            "?2004h" => self.marks_pastes = true,
            "?2004l" => self.marks_pastes = false,
            "?u" if supported.is_some() => {
                self.press(&format!("\x1b[?{}u", self.features));
            }
            "?u" => {}
            _ if let Some(new) = new_features() => {
                self.features = supported.map_or(self.features, |supported| new & supported);
            }
            _ => panic!("unexpected sequence {sequence:?}"),
        }
    }

    pub fn read_reports(&mut self) {
        let mut buffer = [0; 4096];
        while let Ok(length @ 1..) = self.reports.read(&mut buffer) {
            self.unread.extend(&buffer[..length]);
        }
        while let Some(end) = self.unread.iter().position(|&byte| byte == b'\n') {
            let line: Vec<u8> = self.unread.drain(..=end).collect();
            // The test runner of the program writes to the same place.
            let line = String::from_utf8(line).unwrap();
            if let Some((_, report)) = line.trim_end().split_once(REPORT) {
                self.reported.push(report.to_owned());
            }
        }
    }
}

impl Drop for Emulator {
    fn drop(&mut self) {
        // A test that failed leaves the program running.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn ended_by(status: ExitStatus) -> Option<Signal> {
    status.signal().and_then(Signal::from_named_raw)
}
