use std::{
    error::Error,
    fmt,
    io::{self, IsTerminal},
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use cam_recorder_config::KeyboardBinding;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
};

use crate::{
    Input, MonotonicNanos, RecordingRequest, RequestSource, StopCause, StopRequest, StopSignals,
    keys::{KeyAction, KeyReader},
    signals::{Claim, has_continued, note_stop, without_job_control},
    stop::{Handling, deliver},
    terminal::{AT_ONCE, Answer, KeyMode, PATIENT, REQUIRED_FEATURES, Terminal, undo},
};

/// How long a terminal may take to answer. Nearly every terminal answers at once,
/// also to say that it lacks the protocol, so only slow connections need this.
const ANSWER_LIMIT: Duration = Duration::from_secs(1);

/// How often to look at everything that nothing announces: who has the foreground, whether
/// the recorder has continued, and whether a terminal that has stalled takes output again.
const LOOK_INTERVAL: Duration = Duration::from_millis(200);

/// Reads the keys of a terminal in a thread of its own.
///
/// One press of the configured key together with Ctrl sends one
/// [`Input::Request`], and Ctrl+C sends [`Input::Stop`]. The terminal has to know the
/// [Kitty keyboard protocol](https://sw.kovidgoyal.net/kitty/keyboard-protocol/),
/// because others report a held key as many presses.
///
/// The kernel makes no signal from Ctrl+C meanwhile, because the character could be part of
/// a paste. It does so again as soon as this stops reading, also after a failure.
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
/// A signal that ends the process waits at most 1 s for a change of the terminal that is
/// going on in another thread. If that thread gets no processor time for so long, its
/// change can remain.
///
/// Nothing can restore the terminal after `SIGKILL`, or while `SIGSTOP` suspends the
/// recorder. It may then show no typed text, and it sends sequences instead of control
/// characters until it is reset from the menu of its window or closed, or until the
/// recorder continues. A recorder that continues in the background gives the terminal
/// back, and takes it again in the foreground. If the shell has set a keyboard mode of its
/// own by then, giving it back overwrites that, because the recorder cannot know it.
///
/// # Blocking
///
/// Only the thread waits for the terminal. [`Self::open`] takes at most about 3 s and
/// [`Self::close`] less than 1 s, even if the terminal has stalled.
/// After that, the end of the process tries for one more second.
#[derive(Debug)]
pub struct Keyboard {
    thread: Option<JoinHandle<Result<(), Errno>>>,
    status: Arc<KeyboardStatus>,
    // A caller can keep the status long after the keyboard has closed.
    wake: Option<Arc<OwnedFd>>,
    _claim: Claim,
    _signals: Arc<Handling>,
}

/// Remains readable after the reader exits, including during a concurrent close.
#[derive(Debug, Default)]
pub struct KeyboardStatus {
    closing: AtomicBool,
    detached: AtomicBool,
}

impl KeyboardStatus {
    fn request_close(&self, wake: Option<&OwnedFd>) {
        self.closing.store(true, Ordering::Release);
        if let Some(wake) = wake {
            // One write for the lifetime of the reader. If it fails, the
            // regular foreground check still notices the flag.
            let _ = rustix::io::write(wake, &1_u64.to_ne_bytes());
        }
    }

    /// The recorder ignored SIGHUP and lost its terminal. The reader has
    /// stopped and attempted restoration. [`Keyboard::close`] reports any error.
    pub fn detached(&self) -> bool {
        self.detached.load(Ordering::Acquire)
    }
}

impl Keyboard {
    /// Checks that `terminal` is a terminal and that keys go to this process, without
    /// changing anything.
    pub fn check(terminal: impl AsFd) -> Result<(), KeyboardError> {
        let terminal = terminal.as_fd();
        if !terminal.is_terminal() {
            return Err(KeyboardError::NoTerminal);
        }
        match open_terminal(terminal)?.has_foreground() {
            Ok(true) => Ok(()),
            Ok(false) => Err(KeyboardError::Background),
            Err(_) => Err(KeyboardError::OtherSession),
        }
    }

    /// Changes the mode of `terminal`, normally standard input, and begins to read.
    ///
    /// Of the keys pressed before this returns, only Ctrl+C is sure to count. A request
    /// may count from the moment the terminal has changed. If this fails, all of them are
    /// lost, also Ctrl+C.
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
        static IS_OPEN: AtomicBool = AtomicBool::new(false);
        let claim = Claim::new(&IS_OPEN, "another keyboard is open already")
            .map_err(KeyboardError::Failed)?;
        let terminal = open_terminal(terminal)?;
        let status = Arc::default();
        let mut reader = Reader {
            mode: KeyMode::new(&terminal).map_err(change_failed)?,
            terminal,
            state: State::Reading,
            next_look: Instant::now(),
            keys: KeyReader::new(letter),
            status: Arc::clone(&status),
            stop_on_hangup: signals.stop_on_hangup,
            inputs: signals.inputs.clone(),
        };
        reader.negotiate()?;
        let wake = close_event().map(Arc::new);
        let reader_wake = wake.clone();
        let thread = thread::Builder::new()
            .name("keyboard".into())
            .spawn(move || without_job_control(|| reader.run(reader_wake.as_deref())))
            .map_err(KeyboardError::Failed)?;
        Ok(Self {
            thread: Some(thread),
            status,
            wake,
            _claim: claim,
            _signals: signals,
        })
    }

    /// Watch for a lost terminal without competing for the next recorder input.
    pub fn status(&self) -> Arc<KeyboardStatus> {
        Arc::clone(&self.status)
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
        self.status.request_close(self.wake.as_deref());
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
    next_look: Instant,
    keys: KeyReader,
    status: Arc<KeyboardStatus>,
    stop_on_hangup: bool,
    inputs: Sender<Input>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Reading,
    /// Keys count, but the terminal has not yet taken everything that changes its mode.
    Changing,
    /// The terminal belongs to another job, normally the shell.
    Background,
    /// The terminal is gone or failed.
    Ended,
    /// Only the keyboard ends. Restore the terminal now, even if the
    /// recorder will keep running for a long time.
    Detached,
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

    fn run(mut self, wake: Option<&OwnedFd>) -> Result<(), Errno> {
        // Without its thread, the keyboard would lose requests silently.
        match catch_unwind(AssertUnwindSafe(|| self.watch(wake))) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => self.fail(&error),
            Err(_) => self.fail(&"its thread panicked"),
        }
        let restored = undo();
        if self.state == State::Detached {
            self.status.detached.store(true, Ordering::Release);
        }
        restored
    }

    /// Returns when the keyboard is closed.
    fn watch(&mut self, wake: Option<&OwnedFd>) -> io::Result<()> {
        while !self.status.closing.load(Ordering::Acquire) {
            if self.next_look <= Instant::now() {
                self.next_look = Instant::now() + LOOK_INTERVAL;
                self.look();
            }
            let left = self.next_look.saturating_duration_since(Instant::now());
            match wait(self.terminal.as_fd(), self.state, wake, left)? {
                Ready::Terminal => self.read_terminal(MonotonicNanos::now()),
                Ready::Close => break,
                Ready::CheckAgain => {}
            }
        }
        Ok(())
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
            Arrival::NotOurs => self.look(),
            Arrival::Closed => self.closed(now),
            Arrival::Failed(error) => self.fail(&io::Error::from(error)),
        }
    }

    /// Changes the terminal if it is ours, and undoes that if it is not. If it has
    /// stalled, the next look tries again, and keys are still read.
    fn look(&mut self) {
        if matches!(self.state, State::Ended | State::Detached) {
            return;
        }
        match self.terminal.has_foreground() {
            Ok(true) => {}
            Ok(false) => {
                self.state = State::Background;
                let _ = undo();
                return;
            }
            Err(_) if self.terminal.is_closed() => return self.closed(MonotonicNanos::now()),
            // The shell is gone, but the window is still open.
            Err(Errno::NOTTY) if !self.stop_on_hangup => {
                self.state = State::Detached;
                return;
            }
            Err(_) => return self.fail(&"the terminal does not control the recorder any more"),
        }
        let is_changed = !has_continued() && self.mode.is_in_force();
        if self.state == State::Reading && is_changed {
            return;
        }
        self.state = State::Changing;
        match self.mode.apply(AT_ONCE) {
            Ok(()) => self.state = State::Reading,
            Err(Errno::TIMEDOUT) => {}
            Err(_) if self.terminal.is_closed() => self.closed(MonotonicNanos::now()),
            Err(_) if !self.terminal.is_in_foreground() => self.state = State::Background,
            Err(error) => self.fail(&io::Error::from(error)),
        }
    }

    fn closed(&mut self, detected: MonotonicNanos) {
        if self.stop_on_hangup {
            self.state = State::Ended;
            self.send(Input::Stop(StopRequest {
                cause: StopCause::TerminalClosed,
                detected,
            }));
        } else {
            self.state = State::Detached;
        }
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
        deliver(&self.inputs, input, note_stop);
    }
}

/// Optional so a descriptor limit cannot prevent keyboard use.
fn close_event() -> Option<OwnedFd> {
    #[cfg(target_os = "linux")]
    {
        use rustix::event::{EventfdFlags, eventfd};
        eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK).ok()
    }
    #[cfg(not(target_os = "linux"))]
    None
}

#[derive(Debug, PartialEq, Eq)]
enum Ready {
    Terminal,
    Close,
    CheckAgain,
}

fn wait(
    terminal: BorrowedFd<'_>,
    state: State,
    wake: Option<&OwnedFd>,
    left: Duration,
) -> Result<Ready, Errno> {
    let wanted = match state {
        State::Reading | State::Changing => PollFlags::IN,
        State::Background | State::Ended => PollFlags::empty(),
        State::Detached => return Ok(Ready::Close),
    };
    let input = PollFd::from_borrowed_fd(terminal, wanted);
    let mut sources = [input.clone(), input];
    // A closed terminal is always ready. Once reported, watch only the wake.
    let first = usize::from(state == State::Ended);
    let end = if let Some(wake) = wake {
        sources[1] = PollFd::new(wake, PollFlags::IN);
        2
    } else {
        1
    };
    // At most `LOOK_INTERVAL`, which a `Timespec` can hold.
    let timeout = Timespec::try_from(left).ok();
    match poll(&mut sources[first..end], timeout.as_ref()) {
        Ok(0) | Err(Errno::INTR) => Ok(Ready::CheckAgain),
        // Preserve a simultaneous key or hangup before checking the close flag.
        Ok(_) if !sources[0].revents().is_empty() => Ok(Ready::Terminal),
        Ok(_) => Ok(Ready::Close),
        Err(error) => Err(error),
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
    /// The terminal does not control the recorder, for example under `setsid` and `su -c` or
    /// in some containers. Nothing then tells whether another program is using it.
    OtherSession,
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
            Self::OtherSession => (
                "keyboard requests require the terminal that controls the recorder",
                "Start it from the shell of that terminal, without setsid or su -c",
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
    use std::sync::mpsc;

    use rustix::termios::tcgetattr;

    use super::*;
    use crate::terminal::tests::terminal;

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
            state: State::Reading,
            next_look: Instant::now(),
            keys: KeyReader::new('r'),
            status: Arc::default(),
            stop_on_hangup: true,
            inputs,
        };
        // It ends when it is closed.
        let status = Arc::clone(&reader.status);
        let thread = thread::spawn(|| reader.run(None));
        let Ok(Input::Failed(error)) = receiver.recv() else {
            panic!("no failure");
        };
        // The terminal of this test controls nobody.
        assert_eq!(
            error.to_string(),
            "could not read the keyboard: the terminal does not control the recorder any more"
        );
        assert_eq!(settings(), before);
        assert!(!status.detached());
        status.request_close(None);
        assert_eq!(thread.join().unwrap(), Ok(()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn closing_wakes_the_poll_without_hiding_a_simultaneous_hangup() {
        let (input, writer) = io::pipe().unwrap();
        let event = close_event().unwrap();
        let status = KeyboardStatus::default();
        let ready = |state, wake| wait(input.as_fd(), state, wake, Duration::ZERO).unwrap();
        assert_eq!(ready(State::Reading, Some(&event)), Ready::CheckAgain);
        // Close between checking the flag and entering poll must not get lost.
        status.request_close(Some(&event));
        assert!(status.closing.load(Ordering::Acquire));
        for state in [
            State::Reading,
            State::Changing,
            State::Background,
            State::Ended,
        ] {
            assert_eq!(ready(state, Some(&event)), Ready::Close);
        }
        // A foreground key still counts, but a background key belongs to the shell.
        assert_eq!(rustix::io::write(&writer, b"r").unwrap(), 1);
        assert_eq!(ready(State::Reading, Some(&event)), Ready::Terminal);
        assert_eq!(ready(State::Changing, Some(&event)), Ready::Terminal);
        assert_eq!(ready(State::Background, Some(&event)), Ready::Close);
        // Leave only the hangup alongside the close request.
        let mut key = [0];
        assert_eq!(rustix::io::read(&input, &mut key).unwrap(), 1);
        assert_eq!(key, *b"r");
        drop(writer);
        assert_eq!(ready(State::Reading, Some(&event)), Ready::Terminal);
        assert_eq!(ready(State::Background, Some(&event)), Ready::Terminal);
        assert_eq!(ready(State::Ended, Some(&event)), Ready::Close);
        assert_eq!(ready(State::Ended, None), Ready::CheckAgain);
        assert_eq!(ready(State::Detached, None), Ready::Close);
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
