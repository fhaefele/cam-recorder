use std::{
    error::Error,
    fmt, io,
    os::fd::{AsFd, BorrowedFd},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, mpsc::Sender},
    thread::{self, JoinHandle},
    time::Duration,
};

use cam_recorder_config::KeyboardBinding;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
    termios::isatty,
};

use crate::{
    Input, MonotonicNanos, RecordingRequest, RequestSource, StopCause, StopRequest, StopSignals,
    keys::{KeyAction, KeyReader},
    signals::{Pipe, SignalPipe, without_job_control},
    stop::Handling,
    terminal::{AT_ONCE, Answer, KeyMode, PATIENT, REQUIRED_FEATURES, Terminal, undo},
};

/// How long a terminal may take to answer. Nearly every terminal answers at once,
/// also to say that it lacks the protocol, so only slow connections need this.
const ANSWER_LIMIT: Duration = Duration::from_secs(1);

/// How often to look for the foreground, which not every shell announces, and to repeat
/// a change of a terminal that has stalled.
const RETRY: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 200_000_000,
};

/// Reads the keys of a terminal in a thread of its own.
///
/// One press of the configured key together with Ctrl sends one
/// [`Input::Request`], and Ctrl+C sends [`Input::Stop`]. The terminal has to know the
/// [Kitty keyboard protocol](https://sw.kovidgoyal.net/kitty/keyboard-protocol/),
/// because others report a held key as many presses.
///
/// # The terminal comes back to normal
///
/// - when this is closed or dropped, also by an error or a panic;
/// - when a signal ends the process, except for `SIGKILL` and the signals 32 and 33,
///   which the C library keeps for itself;
/// - when the process calls [`std::process::exit`].
///
/// If the terminal has stalled, its settings in the kernel come back at once, but it
/// cannot be told to report keys as before. [`Self::close`] and the end of the process
/// try that again.
///
/// Nothing can restore the terminal after `SIGKILL`, or while `SIGSTOP` suspends the
/// recorder. It may then show no typed text, and it sends sequences instead of control
/// characters until it is reset from the menu of its window or closed, or until the
/// recorder continues. A recorder that continues in the background gives the terminal
/// back, and takes it again in the foreground.
///
/// # Blocking
///
/// Only the thread waits for the terminal. [`Self::open`] takes at most about 3 s and
/// [`Self::close`] about half a second, even if the terminal has stalled.
/// After that, the end of the process tries for one more second.
#[derive(Debug)]
pub struct Keyboard {
    thread: Option<JoinHandle<Result<(), Errno>>>,
    /// Tells when the process was suspended and continues.
    continued: SignalPipe,
    _signals: Arc<Handling>,
}

impl Keyboard {
    /// Checks that `terminal` is a terminal and that keys go to this process, without
    /// changing anything.
    pub fn check(terminal: impl AsFd) -> Result<(), KeyboardError> {
        let terminal = terminal.as_fd();
        if !isatty(terminal) {
            return Err(KeyboardError::NoTerminal);
        }
        if open_terminal(terminal)?.is_in_foreground() {
            Ok(())
        } else {
            Err(KeyboardError::Background)
        }
    }

    /// Changes the mode of `terminal`, normally standard input, and begins to read.
    ///
    /// Of the keys pressed before this returns, only Ctrl+C is sure to count. A request
    /// may count from the moment the terminal has changed.
    pub fn open(
        terminal: impl AsFd,
        binding: &KeyboardBinding,
        signals: &StopSignals,
    ) -> Result<Self, KeyboardError> {
        Self::check(&terminal)?;
        without_job_control(|| {
            Self::start(terminal.as_fd(), binding.letter(), signals.shared.clone())
        })
    }

    fn start(
        terminal: BorrowedFd<'_>,
        letter: char,
        signals: Arc<Handling>,
    ) -> Result<Self, KeyboardError> {
        let terminal = open_terminal(terminal)?;
        // First, because it fails if another keyboard is open.
        let continued = SignalPipe::install(&[libc::SIGCONT]).map_err(KeyboardError::Failed)?;
        let mut reader = Reader {
            mode: KeyMode::new(&terminal).map_err(change_failed)?,
            terminal,
            state: State::Reading { complete: true },
            keys: KeyReader::new(letter),
            pipe: continued.pipe,
            inputs: signals.inputs.clone(),
        };
        reader.negotiate()?;
        let thread = thread::Builder::new()
            .name("keyboard".into())
            .spawn(move || without_job_control(|| reader.run()))
            .map_err(KeyboardError::Failed)?;
        Ok(Self {
            thread: Some(thread),
            continued,
            _signals: signals,
        })
    }

    /// Stops reading and restores the terminal. An error means that the terminal still
    /// reports keys as sequences.
    pub fn close(mut self) -> io::Result<()> {
        self.end()
    }

    fn end(&mut self) -> io::Result<()> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        self.continued.pipe.close();
        match thread.join() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(terminal_error("restore", error)),
            Err(_) => Err(io::Error::other("the keyboard thread panicked")),
        }
    }
}

impl Drop for Keyboard {
    fn drop(&mut self) {
        // Use `close` to learn about a failure.
        let _ = self.end();
    }
}

/// The thread that owns the terminal.
struct Reader {
    terminal: Terminal,
    mode: KeyMode,
    state: State,
    keys: KeyReader,
    pipe: &'static Pipe,
    inputs: Sender<Input>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Reading {
        /// Whether the terminal has taken everything that changes its mode.
        complete: bool,
    },
    /// The terminal belongs to another job, normally the shell.
    Background,
    /// The terminal is gone or failed.
    Ended,
}

impl Reader {
    fn negotiate(&mut self) -> Result<(), KeyboardError> {
        self.mode.apply(PATIENT).map_err(change_failed)?;
        // A request needs the recorder to be ready, but Ctrl+C counts at any time.
        let before = self.ask(&[KeyAction::Stop])?;
        let features = before.features.ok_or(KeyboardError::NoProtocol)?;
        self.mode.use_protocol(features, before.marks_pastes);
        self.mode.apply(PATIENT).map_err(change_failed)?;
        let features = self
            .ask(&[KeyAction::Stop, KeyAction::Request])?
            .features
            .unwrap_or_default();
        if features & REQUIRED_FEATURES != REQUIRED_FEATURES {
            return Err(KeyboardError::NoKeyReleases);
        }
        Ok(())
    }

    /// Sends the keys in `counted` that were typed before the terminal answered. An outer
    /// program may have turned on the protocol already.
    fn ask(&mut self, counted: &[KeyAction]) -> Result<Answer, KeyboardError> {
        let asked = MonotonicNanos::now();
        let answer = self
            .terminal
            .ask(ANSWER_LIMIT)
            .map_err(change_failed)?
            .ok_or(KeyboardError::NoAnswer)?;
        for &byte in &answer.received {
            if let Some((action, detected)) = self.keys.feed(byte, asked)
                && counted.contains(&action)
            {
                self.send_key(action, detected);
            }
        }
        Ok(answer)
    }

    fn run(mut self) -> Result<(), Errno> {
        // Without its thread, the keyboard would lose requests silently.
        match catch_unwind(AssertUnwindSafe(|| self.watch())) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => self.fail(&error),
            Err(_) => self.fail(&"its thread panicked"),
        }
        undo()
    }

    /// Returns when the keyboard is closed.
    fn watch(&mut self) -> io::Result<()> {
        loop {
            let (wanted, timeout) = match self.state {
                State::Reading { complete: true } => (PollFlags::IN, None),
                State::Reading { complete: false } => (PollFlags::IN, Some(&RETRY)),
                State::Background => (PollFlags::empty(), Some(&RETRY)),
                State::Ended => (PollFlags::empty(), None),
            };
            let mut ready = [
                PollFd::from_borrowed_fd(self.pipe.as_fd(), PollFlags::IN),
                PollFd::from_borrowed_fd(self.terminal.as_fd(), wanted),
            ];
            // A closed terminal is always ready.
            let watched = if self.state == State::Ended { 1 } else { 2 };
            let count = match poll(&mut ready[..watched], timeout) {
                Err(Errno::INTR) => continue,
                result => result?,
            };
            let now = MonotonicNanos::now();
            let was_continued = !ready[0].revents().is_empty();
            if was_continued {
                self.keys.forget_held();
            }
            if watched == 2 && !ready[1].revents().is_empty() {
                self.read_terminal(now);
            }
            if was_continued && self.pipe.read(&mut [0; 16])?.is_none() {
                return Ok(());
            }
            if was_continued || count == 0 {
                self.settle();
            }
        }
    }

    fn read_terminal(&mut self, now: MonotonicNanos) {
        let mut buffer = [0; 1024];
        // Keys in the background are not for the recorder.
        let result = match self.terminal.is_in_foreground() {
            true => self.terminal.read(&mut buffer),
            false => Ok(0),
        };
        let is_ours = self.terminal.is_in_foreground();
        match Arrival::judge(result, self.terminal.is_closed(), is_ours) {
            Arrival::Keys(length) => {
                for &byte in &buffer[..length] {
                    if let Some((action, detected)) = self.keys.feed(byte, now) {
                        self.send_key(action, detected);
                    }
                }
            }
            Arrival::Nothing => {}
            Arrival::NotOurs => self.settle(),
            Arrival::Closed => self.closed(now),
            Arrival::Failed(error) => self.fail(&io::Error::from(error)),
        }
    }

    /// Changes the terminal if it is ours, and undoes that if it is not. If it has
    /// stalled, that is tried again later, and keys are still read.
    fn settle(&mut self) {
        if self.state == State::Ended {
            return;
        }
        if !self.terminal.is_in_foreground() {
            self.state = State::Background;
            let _ = undo();
            return;
        }
        if self.state == State::Background {
            self.keys.forget_held();
        }
        self.state = match self.mode.apply(AT_ONCE) {
            Ok(()) => State::Reading { complete: true },
            Err(Errno::TIMEDOUT) => State::Reading { complete: false },
            Err(_) if self.terminal.is_closed() => return self.closed(MonotonicNanos::now()),
            Err(_) if !self.terminal.is_in_foreground() => State::Background,
            Err(error) => return self.fail(&io::Error::from(error)),
        };
    }

    fn closed(&mut self, detected: MonotonicNanos) {
        self.state = State::Ended;
        self.send(Input::Stop(StopRequest {
            cause: StopCause::TerminalClosed,
            detected,
        }));
    }

    fn fail(&mut self, error: &dyn fmt::Display) {
        self.state = State::Ended;
        // `close` tries again and reports a failure.
        let _ = undo();
        self.send(Input::Failed(io::Error::other(format!(
            "could not read the keyboard: {error}"
        ))));
    }

    fn send_key(&self, action: KeyAction, detected: MonotonicNanos) {
        self.send(match action {
            KeyAction::Request => Input::Request(RecordingRequest {
                source: RequestSource::Keyboard,
                detected,
            }),
            KeyAction::Stop => Input::Stop(StopRequest {
                cause: StopCause::CtrlC,
                detected,
            }),
        });
    }

    fn send(&self, input: Input) {
        // Nobody listens any more if the session has ended.
        let _ = self.inputs.send(input);
    }
}

/// What reading the terminal brought.
#[derive(Debug, PartialEq, Eq)]
enum Arrival {
    Keys(usize),
    Nothing,
    /// Another job has the terminal, even if that happened only during the read.
    NotOurs,
    Closed,
    Failed(Errno),
}

impl Arrival {
    fn judge(result: Result<usize, Errno>, is_closed: bool, is_ours: bool) -> Self {
        match result {
            // What was typed just before the end is still there.
            Ok(length @ 1..) => Self::Keys(length),
            _ if is_closed => Self::Closed,
            _ if !is_ours => Self::NotOurs,
            Ok(0) => Self::Nothing,
            Err(error) => Self::Failed(error),
        }
    }
}

/// Why no keys can be read. The terminal is as it was before, unless it has stalled.
#[derive(Debug)]
pub enum KeyboardError {
    NoTerminal,
    /// The recorder runs in the background, so keys go to the shell.
    Background,
    NoAnswer,
    NoProtocol,
    /// The terminal knows the protocol but does not tell when a key is released.
    NoKeyReleases,
    Failed(io::Error),
}

impl fmt::Display for KeyboardError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        const OTHER_TERMINAL: &str = "Run the recorder outside tmux and screen, in a terminal \
            such as Kitty, Ghostty or foot";
        const OR_WITHOUT: &str = "or set recording.keyboard_enabled = false";
        let (problem, advice) = match self {
            Self::NoTerminal => (
                "keyboard requests require an interactive terminal",
                "Run the recorder in one",
            ),
            Self::Background => (
                "keyboard requests require the recorder to run in the foreground of its terminal",
                "Start it without &",
            ),
            Self::NoAnswer => (
                "keyboard requests require a terminal supporting the Kitty keyboard protocol, \
                 and this one did not answer within 1 s",
                OTHER_TERMINAL,
            ),
            Self::NoProtocol => (
                "keyboard requests require a terminal supporting the Kitty keyboard protocol",
                OTHER_TERMINAL,
            ),
            Self::NoKeyReleases => (
                "terminal cannot report Kitty keyboard press, repeat, and release events",
                OTHER_TERMINAL,
            ),
            Self::Failed(error) => {
                return write!(
                    formatter,
                    "could not use the keyboard: {error}. Try another terminal, {OR_WITHOUT}"
                );
            }
        };
        write!(formatter, "{problem}. {advice}, {OR_WITHOUT}")
    }
}

impl Error for KeyboardError {}

fn open_terminal(terminal: BorrowedFd<'_>) -> Result<Terminal, KeyboardError> {
    Terminal::open(terminal).map_err(|error| KeyboardError::Failed(terminal_error("open", error)))
}

fn change_failed(error: Errno) -> KeyboardError {
    KeyboardError::Failed(terminal_error("change", error))
}

fn terminal_error(action: &str, error: Errno) -> io::Error {
    let error = io::Error::from(error);
    let kind = error.kind();
    let cause = if kind == io::ErrorKind::TimedOut {
        "it did not accept the complete control sequence".to_owned()
    } else {
        error.to_string()
    };
    io::Error::new(kind, format!("could not {action} the terminal: {cause}"))
}

#[cfg(test)]
mod tests {
    use std::{
        os::fd::OwnedFd,
        sync::{Mutex, MutexGuard, mpsc},
        time::Instant,
    };

    use rustix::{
        fs::{Mode, OFlags, open},
        io::ioctl_fionread,
        pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
        termios::tcgetattr,
    };

    use super::*;

    /// The process can change only one terminal at a time.
    fn terminal() -> (MutexGuard<'static, ()>, OwnedFd, Terminal) {
        static ONE: Mutex<()> = Mutex::new(());
        let guard = ONE.lock().unwrap();
        let screen = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&screen).unwrap();
        unlockpt(&screen).unwrap();
        let name = ptsname(&screen, Vec::new()).unwrap();
        let device = open(name, OFlags::RDWR | OFlags::NOCTTY, Mode::empty()).unwrap();
        (guard, screen, Terminal::open(device.as_fd()).unwrap())
    }

    #[test]
    fn what_was_typed_for_the_recorder_does_not_reach_the_shell() {
        let (_guard, screen, terminal) = terminal();
        let mode = KeyMode::new(&terminal).unwrap();
        mode.apply(PATIENT).unwrap();
        rustix::io::write(&screen, b"rm\n").unwrap();
        while ioctl_fionread(terminal.as_fd()) != Ok(3) {
            thread::sleep(Duration::from_millis(1));
        }
        undo().unwrap();
        assert_eq!(ioctl_fionread(terminal.as_fd()), Ok(0));
    }

    #[test]
    fn a_stalled_terminal_does_not_delay_the_settings_of_the_kernel() {
        let (_guard, _screen, terminal) = terminal();
        let settings = || format!("{:?}", tcgetattr(terminal.as_fd()).unwrap());
        let before = settings();
        let mode = KeyMode::new(&terminal).unwrap();
        mode.use_protocol(0, false);
        while rustix::io::write(terminal.as_fd(), b".").is_ok() {}

        let restores_first = || {
            assert_eq!(mode.apply(AT_ONCE), Err(Errno::TIMEDOUT));
            thread::scope(|scope| {
                let undoing = scope.spawn(|| (undo(), Instant::now()));
                while settings() != before {
                    thread::yield_now();
                }
                let restored = Instant::now();
                let (result, ended) = undoing.join().unwrap();
                assert_eq!(result, Err(Errno::TIMEDOUT));
                restored + PATIENT / 2 < ended
            })
        };
        // On a busy computer, this thread may look too late.
        assert!((0..20).any(|_| restores_first()));
    }

    #[test]
    fn a_keyboard_that_fails_is_reported_and_restores_the_terminal() {
        let (_guard, _screen, terminal) = terminal();
        let settings = || format!("{:?}", tcgetattr(terminal.as_fd()).unwrap());
        let before = settings();
        let (inputs, receiver) = mpsc::channel();
        let mode = KeyMode::new(&terminal).unwrap();
        mode.apply(PATIENT).unwrap();
        assert_ne!(settings(), before);
        let reader = Reader {
            terminal: terminal.clone(),
            mode,
            state: State::Reading { complete: true },
            keys: KeyReader::new('r'),
            pipe: Pipe::broken(),
            inputs,
        };
        assert_eq!(reader.run(), Ok(()));
        let Ok(Input::Failed(error)) = receiver.try_recv() else {
            panic!("no failure");
        };
        assert!(
            error
                .to_string()
                .starts_with("could not read the keyboard: "),
            "{error}"
        );
        assert_eq!(settings(), before);
    }

    #[test]
    fn an_error_while_another_job_takes_the_terminal_is_no_failure() {
        let error = Err(Errno::IO);
        assert_eq!(Arrival::judge(error, false, false), Arrival::NotOurs);
        assert_eq!(
            Arrival::judge(error, false, true),
            Arrival::Failed(Errno::IO)
        );
        assert_eq!(Arrival::judge(error, true, false), Arrival::Closed);
        assert_eq!(Arrival::judge(Ok(3), true, false), Arrival::Keys(3));
    }
}
