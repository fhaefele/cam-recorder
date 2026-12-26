use std::{
    error::Error,
    fmt, io,
    os::fd::{AsFd, BorrowedFd},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    thread::{self, JoinHandle},
    time::Duration,
};

use cam_recorder_config::KeyboardBinding;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
    process::{Signal, kill_current_process_group},
    termios::isatty,
};

use crate::{
    Input, MonotonicNanos, RecordingRequest, RequestSource, StopCause, StopRequest, StopSignals,
    keys::{KeyAction, KeyReader},
    signals::{Closer, CrashHandlers, SignalPipe, is_ignored, without_job_control},
    stop::Handling,
    terminal::{FEATURES, KeyMode, Terminal},
};

/// How long a terminal may take to answer. Nearly every terminal answers at once,
/// also to say that it lacks the protocol, so only slow connections need this.
const ANSWER_LIMIT: Duration = Duration::from_secs(1);

/// How often a recorder in the background checks whether it is in the foreground.
/// Not every shell tells it.
const FOREGROUND_CHECK: Timespec = Timespec {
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
/// - when a signal ends the process, except for `SIGKILL`, and when the process
///   calls [`std::process::exit`];
/// - while the recorder is suspended. Ctrl+Z suspends it like any other program,
///   unless it is the configured key. Nobody receives images in that time.
///
/// Nothing can restore the terminal after `SIGKILL`. It may then show no typed text,
/// and it sends sequences instead of control characters until it is reset from the
/// menu of its window or closed.
///
/// # Blocking
///
/// Only the thread waits for the terminal. It never waits for output, except when it
/// changes the mode, and then for at most a quarter of a second. [`Self::open`] takes
/// at most about 3 s and [`Self::close`] about half a second, even if the terminal
/// has stalled.
#[derive(Debug)]
pub struct Keyboard {
    closer: Closer,
    thread: Option<JoinHandle<Result<(), Errno>>>,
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
    /// Keys pressed before this returns may already have sent inputs.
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
        stop: Arc<Handling>,
    ) -> Result<Self, KeyboardError> {
        let terminal = open_terminal(terminal)?;
        let mut signals = vec![libc::SIGCONT];
        if !is_ignored(libc::SIGTSTP).map_err(KeyboardError::Failed)? {
            signals.push(libc::SIGTSTP);
        }
        let signals = SignalPipe::install(&signals).map_err(KeyboardError::Failed)?;
        let closer = signals.closer();
        let crash_handlers = CrashHandlers::install().map_err(KeyboardError::Failed)?;

        let failed = |error| KeyboardError::Failed(terminal_error(error));
        let mut mode = KeyMode::enter(&terminal).map_err(failed)?;
        let before = terminal
            .ask(ANSWER_LIMIT)
            .map_err(failed)?
            .ok_or(KeyboardError::NoAnswer)?;
        if before.features.is_none() {
            return Err(KeyboardError::NoProtocol);
        }
        let started = MonotonicNanos::now();
        mode.start_protocol(before.marks_pastes).map_err(failed)?;
        let after = terminal
            .ask(ANSWER_LIMIT)
            .map_err(failed)?
            .ok_or(KeyboardError::NoAnswer)?;
        if !after
            .features
            .is_some_and(|features| features & FEATURES == FEATURES)
        {
            return Err(KeyboardError::NoKeyReleases);
        }

        let mut reader = Reader {
            terminal,
            state: State::Reading(mode),
            marks_pastes: before.marks_pastes,
            letter,
            keys: KeyReader::new(letter),
            signals,
            stop,
        };
        // Ctrl+C may already be among the answers.
        reader.interpret(&after.received, started);
        let thread = thread::Builder::new()
            .name("keyboard".into())
            .spawn(move || {
                let _crash_handlers = crash_handlers;
                without_job_control(|| reader.run())
            })
            .map_err(KeyboardError::Failed)?;
        Ok(Self {
            closer,
            thread: Some(thread),
        })
    }

    /// Stops reading and restores the terminal. An error means that the terminal may
    /// still be in the wrong mode.
    pub fn close(mut self) -> io::Result<()> {
        self.end()
    }

    fn end(&mut self) -> io::Result<()> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        self.closer.close();
        match thread.join() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(terminal_error(error)),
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
    state: State,
    marks_pastes: bool,
    letter: char,
    keys: KeyReader,
    signals: SignalPipe,
    stop: Arc<Handling>,
}

enum State {
    Reading(KeyMode),
    /// The terminal belongs to another job, normally the shell.
    Background,
    /// The terminal is gone or failed.
    Ended,
}

impl Reader {
    fn run(mut self) -> Result<(), Errno> {
        // Without its thread, the keyboard would lose requests silently.
        let result = catch_unwind(AssertUnwindSafe(|| self.read_until_closed()));
        let result = result.unwrap_or_else(|_| {
            self.fail(io::Error::other("the keyboard thread panicked"));
            Ok(())
        });
        self.leave().and(result)
    }

    fn read_until_closed(&mut self) -> Result<(), Errno> {
        loop {
            let (wanted, timeout) = match self.state {
                State::Reading(_) => (PollFlags::IN, None),
                State::Background => (PollFlags::empty(), Some(&FOREGROUND_CHECK)),
                State::Ended => (PollFlags::empty(), None),
            };
            let mut ready = [
                PollFd::from_borrowed_fd(self.signals.as_fd(), PollFlags::IN),
                PollFd::from_borrowed_fd(self.terminal.as_fd(), wanted),
            ];
            let watched = if matches!(self.state, State::Ended) {
                1
            } else {
                2
            };
            match poll(&mut ready[..watched], timeout) {
                Err(Errno::INTR) => continue,
                result => result?,
            };
            let now = MonotonicNanos::now();
            let has_signal = !ready[0].revents().is_empty();
            let terminal = ready[1].revents();

            // Keys that arrived before a signal count.
            if watched == 2 && !terminal.is_empty() {
                self.read_terminal(now);
            }
            if has_signal {
                let mut buffer = [0; 16];
                let Ok(Some(signals)) = self.signals.read(&mut buffer) else {
                    return Ok(());
                };
                for &signal in signals {
                    if i32::from(signal) == libc::SIGTSTP {
                        self.suspend();
                    }
                    self.resume();
                }
            } else if matches!(self.state, State::Background) {
                self.resume();
            }
        }
    }

    fn read_terminal(&mut self, now: MonotonicNanos) {
        let mut buffer = [0; 1024];
        let result = match self.state {
            State::Reading(_) if self.terminal.is_in_foreground() => {
                self.terminal.read(&mut buffer)
            }
            State::Reading(_) if !self.terminal.is_closed() => {
                self.step_back();
                return;
            }
            _ => Ok(0),
        };
        match result {
            // What was typed just before the end is still there.
            Ok(length) if length > 0 => self.interpret(&buffer[..length], now),
            _ if self.terminal.is_closed() => self.closed(now),
            Ok(_) => {}
            Err(error) => self.fail(terminal_error(error)),
        }
    }

    fn interpret(&mut self, bytes: &[u8], now: MonotonicNanos) {
        for &byte in bytes {
            let Some((action, detected)) = self.keys.feed(byte, now) else {
                continue;
            };
            match action {
                KeyAction::Request => self.send(Input::Request(RecordingRequest {
                    source: RequestSource::Keyboard,
                    detected,
                })),
                KeyAction::Stop => self.send(Input::Stop(StopRequest {
                    cause: StopCause::CtrlC,
                    detected,
                })),
                // Like a terminal without the protocol: the signal goes to the whole
                // job, and thereby also to us.
                KeyAction::Suspend => {
                    let _ = kill_current_process_group(Signal::TSTP);
                }
            }
        }
    }

    /// Gives the terminal back and stops the process until a shell continues it.
    fn suspend(&mut self) {
        let _ = self.leave();
        if let Err(error) = SignalPipe::suspend_process() {
            self.fail(error);
        }
    }

    /// Takes the terminal again if it is ours, and gives it back if it is not.
    fn resume(&mut self) {
        let is_ours = self.terminal.is_in_foreground();
        let result = match &self.state {
            State::Ended => return,
            State::Reading(mode) if is_ours => mode.repeat(),
            State::Reading(_) => {
                self.step_back();
                return;
            }
            State::Background if is_ours => self.enter(),
            State::Background => return,
        };
        if let Err(error) = result {
            if self.terminal.is_closed() {
                self.closed(MonotonicNanos::now());
            } else {
                self.fail(terminal_error(error));
            }
        }
    }

    fn enter(&mut self) -> Result<(), Errno> {
        let mut mode = KeyMode::enter(&self.terminal)?;
        mode.start_protocol(self.marks_pastes)?;
        self.state = State::Reading(mode);
        // Releases in the meantime went to somebody else.
        self.keys = KeyReader::new(self.letter);
        Ok(())
    }

    fn step_back(&mut self) {
        let _ = self.leave();
    }

    fn leave(&mut self) -> Result<(), Errno> {
        match std::mem::replace(&mut self.state, State::Background) {
            State::Reading(mode) => mode.leave(),
            State::Background => Ok(()),
            State::Ended => {
                self.state = State::Ended;
                Ok(())
            }
        }
    }

    fn closed(&mut self, detected: MonotonicNanos) {
        self.state = State::Ended;
        self.send(Input::Stop(StopRequest {
            cause: StopCause::TerminalClosed,
            detected,
        }));
    }

    fn fail(&mut self, error: io::Error) {
        let _ = self.leave();
        self.state = State::Ended;
        self.send(Input::KeyboardFailed(error));
    }

    fn send(&self, input: Input) {
        // Nobody listens any more if the session has ended.
        let _ = self.stop.inputs.send(input);
    }
}

/// Why no keys can be read. The terminal is as it was before.
#[derive(Debug)]
pub enum KeyboardError {
    NoTerminal,
    /// The recorder runs in the background, so keys go to the shell.
    Background,
    Open(io::Error),
    NoAnswer,
    NoProtocol,
    /// The terminal knows the protocol but does not tell when a key is released.
    NoKeyReleases,
    Failed(io::Error),
}

impl fmt::Display for KeyboardError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NoTerminal => "keyboard requests require an interactive terminal",
            Self::Background => {
                "keyboard requests require the recorder to run in the foreground of its terminal"
            }
            Self::Open(error) => {
                return write!(
                    formatter,
                    "could not open the keyboard terminal for negotiation: {error}"
                );
            }
            Self::NoAnswer => {
                "keyboard requests require a terminal supporting the Kitty keyboard protocol, \
                 and this one did not answer within 1 s"
            }
            Self::NoProtocol => {
                "keyboard requests require a terminal supporting the Kitty keyboard protocol"
            }
            Self::NoKeyReleases => {
                "terminal cannot report Kitty keyboard press, repeat, and release events"
            }
            Self::Failed(error) => return error.fmt(formatter),
        })
    }
}

impl Error for KeyboardError {}

fn open_terminal(terminal: BorrowedFd<'_>) -> Result<Terminal, KeyboardError> {
    Terminal::open(terminal).map_err(|error| KeyboardError::Open(error.into()))
}

fn terminal_error(error: Errno) -> io::Error {
    match error {
        Errno::TIMEDOUT => io::Error::new(
            io::ErrorKind::TimedOut,
            "keyboard terminal did not accept the complete control sequence",
        ),
        Errno::BUSY => io::Error::other("the keyboard is already open"),
        _ => error.into(),
    }
}
