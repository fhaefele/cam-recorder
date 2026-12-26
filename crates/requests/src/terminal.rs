//! The mode of the terminal that sends the keys, and how it is undone.

use std::{
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
    ptr,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicI32, AtomicPtr, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{self, OFlags},
    io::Errno,
    process::{Pid, getpgrp, getpid},
    termios::{
        InputModes, LocalModes, OptionalActions, QueueSelector, SpecialCodeIndex, Termios, tcflush,
        tcgetattr, tcgetpgrp, tcsetattr,
    },
    thread::gettid,
};

use crate::{
    csi::{CsiReader, number},
    signals::without_job_control,
};

/// How long a terminal that does not read its input may delay us.
pub const PATIENT: Duration = Duration::from_millis(250);
/// The same at the end of the process, when nothing else can try again.
const LAST_CHANCE: Duration = Duration::from_secs(1);
/// Tries once.
pub const AT_ONCE: Duration = Duration::ZERO;

/// Between two looks at something that will change soon.
const PAUSE: Duration = Duration::from_micros(20);

/// Asks for the active features of the keyboard protocol, for the state of
/// bracketed paste, and for the kind of terminal, which every terminal answers.
const QUERY: &[u8] = b"\x1b[?u\x1b[?2004$p\x1b[c";

/// The features that the keyboard cannot do without: keys as sequences instead of
/// control characters (1), and their repeats and releases (2).
pub const REQUIRED_FEATURES: u32 = 0b11;
/// Also the key of the base layout (4), which not every terminal knows.
const WANTED_FEATURES: u32 = 0b111;

/// What a terminal says about itself.
pub struct Answer {
    /// The active features, if it knows the keyboard protocol.
    pub features: Option<u32>,
    pub marks_pastes: bool,
    /// Everything that was read, including keys.
    pub received: Vec<u8>,
}

/// An own, non-blocking access to the terminal. The one of standard input is shared
/// with other programs, and output that is stuck there would block us too.
#[derive(Clone, Debug)]
pub struct Terminal(Arc<OwnedFd>);

impl Terminal {
    pub fn open(terminal: BorrowedFd<'_>) -> Result<Self, Errno> {
        let device = fs::open(
            format!("/proc/self/fd/{}", terminal.as_raw_fd()),
            OFlags::RDWR | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
            fs::Mode::empty(),
        )?;
        Ok(Self(Arc::new(device)))
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }

    /// Whether keys go to this process and not to another job. Fails if the terminal
    /// belongs to another session, or to none.
    pub fn has_foreground(&self) -> Result<bool, Errno> {
        has_foreground(self.as_fd())
    }

    pub fn is_in_foreground(&self) -> bool {
        self.has_foreground() == Ok(true)
    }

    /// Whether the window or connection behind the terminal was closed.
    pub fn is_closed(&self) -> bool {
        is_closed(self.as_fd())
    }

    /// Returns 0 if nothing is there to read.
    pub fn read(&self, buffer: &mut [u8]) -> Result<usize, Errno> {
        match rustix::io::read(&self.0, buffer) {
            Err(Errno::AGAIN | Errno::INTR) => Ok(0),
            result => result,
        }
    }

    /// Returns `None` if the terminal does not answer in time.
    pub fn ask(&self, limit: Duration) -> Result<Option<Answer>, Errno> {
        let deadline = Instant::now() + limit;
        self.write(QUERY)?;
        let mut answer = Answer {
            features: None,
            marks_pastes: false,
            received: Vec::new(),
        };
        let mut sequences = CsiReader::new();
        let mut buffer = [0; 256];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            // The limit is far below what a `Timespec` can hold.
            let timeout = Timespec::try_from(left).ok();
            let mut waiting = [PollFd::new(&self.0, PollFlags::IN)];
            match poll(&mut waiting, timeout.as_ref()) {
                Ok(0) | Err(Errno::INTR) => continue,
                result => result?,
            };
            let length = self.read(&mut buffer)?;
            if length == 0 && self.is_closed() {
                return Err(Errno::IO);
            }
            let received = &buffer[..length];
            answer.received.extend(received);
            let mut complete = false;
            for &byte in received {
                let Some(sequence) = sequences.feed(byte) else {
                    continue;
                };
                match (sequence.parameters, sequence.last) {
                    ([b'?', features @ ..], b'u') => answer.features = number(features),
                    // 1 is on and 3 is always on.
                    (b"?2004;1$" | b"?2004;3$", b'y') => answer.marks_pastes = true,
                    ([b'?', ..], b'c') => complete = true,
                    _ => {}
                }
            }
            if complete {
                return Ok(Some(answer));
            }
        }
    }

    fn write(&self, bytes: &[u8]) -> Result<(), Errno> {
        write(self.as_fd(), bytes, PATIENT)
    }
}

/// The mode in which a terminal delivers each key at once, and what was before.
///
/// [`CHANGED`] holds it from the first change of the terminal until everything is undone.
/// Both the change and the undo set fixed values, so they can be repeated at any time and
/// by anybody, also in part. The protocol could stack its features instead, but an undo
/// that ran twice would then take away those of an outer program.
#[derive(Debug)]
struct Mode {
    terminal: Terminal,
    /// A child process without a program of its own must not touch the terminal.
    process: Pid,
    settings_before: Termios,
    settings: Termios,
    /// Known once the terminal has answered.
    sequences: OnceLock<Sequences>,
    /// The thread that is changing the terminal at the moment, or 0.
    changing: AtomicI32,
}

#[derive(Debug)]
struct Sequences {
    change: Vec<u8>,
    undo: Vec<u8>,
}

/// The special codes that the recorder sets.
const OWN_CODES: [SpecialCodeIndex; 2] = [SpecialCodeIndex::VMIN, SpecialCodeIndex::VTIME];

/// The mode that is not completely undone, reachable from a signal handler.
static CHANGED: AtomicPtr<Mode> = AtomicPtr::new(ptr::null_mut());

/// The process is ending and may be using the mode in [`CHANGED`].
static ENDING: AtomicBool = AtomicBool::new(false);

/// Owns the mode of the terminal. Dropping this undoes it.
#[derive(Debug)]
pub struct KeyMode(Arc<Mode>);

impl KeyMode {
    /// Only remembers how the terminal is now.
    pub fn new(terminal: &Terminal) -> Result<Self, Errno> {
        // A keyboard that was closed while its terminal had stalled.
        undo()?;
        let settings_before = tcgetattr(terminal.as_fd())?;
        let mut settings = settings_before.clone();
        // No control character means anything to the kernel, because it could be part of a
        // paste. The recorder looks for Ctrl+C itself.
        settings.local_modes -= LocalModes::ICANON | LocalModes::ECHO | LocalModes::ISIG;
        // Every byte arrives as it was sent. A conversion can turn a letter into Ctrl+C.
        settings.input_modes = InputModes::empty();
        settings.special_codes[SpecialCodeIndex::VMIN] = 1;
        settings.special_codes[SpecialCodeIndex::VTIME] = 0;
        Ok(Self(Arc::new(Mode {
            terminal: terminal.clone(),
            process: getpid(),
            settings_before,
            settings,
            sequences: OnceLock::new(),
            changing: AtomicI32::new(0),
        })))
    }

    /// From now on, [`Self::apply`] turns on the protocol too, and marks pastes.
    pub fn use_protocol(&self, features_before: u32, marked_pastes: bool) {
        let mut sequences = Sequences {
            // Also if pastes are marked already, because another program can end that.
            change: format!("\x1b[={WANTED_FEATURES}u\x1b[?2004h").into_bytes(),
            undo: format!("\x1b[={features_before}u").into_bytes(),
        };
        if !marked_pastes {
            sequences.undo.extend(b"\x1b[?2004l");
        }
        // The terminal is asked once.
        let _ = self.0.sequences.set(sequences);
    }

    /// Whether the kernel still has the settings of the recorder.
    pub fn is_in_force(&self) -> bool {
        let Mode { settings, .. } = &*self.0;
        tcgetattr(self.0.terminal.as_fd()).is_ok_and(|now| {
            // Whoever changed the last two may have ended the protocol too.
            self.0.is_in_force(&now)
                && now.output_modes == settings.output_modes
                && now.control_modes == settings.control_modes
        })
    }

    /// Changes the terminal, or changes it again after another program used it. Fails
    /// with [`Errno::TIMEDOUT`] if only the control sequences are missing.
    pub fn apply(&self, limit: Duration) -> Result<(), Errno> {
        let mode = Arc::into_raw(self.0.clone()).cast_mut();
        let changed =
            CHANGED.compare_exchange(ptr::null_mut(), mode, Ordering::SeqCst, Ordering::SeqCst);
        if changed.is_err() {
            // `CHANGED` has this mode already, because only one can exist.
            // SAFETY: The pointer comes from `Arc::into_raw` just now.
            drop(unsafe { Arc::from_raw(mode) });
        }
        // Whoever ends the process announces that before it looks for a change that is going
        // on. So either it waits for this one, or this one does not begin.
        self.0.changing.store(this_thread(), Ordering::SeqCst);
        if ENDING.load(Ordering::SeqCst) {
            self.0.changing.store(0, Ordering::SeqCst);
            return Ok(());
        }
        let terminal = self.0.terminal.as_fd();
        let result = tcsetattr(terminal, OptionalActions::Now, &self.0.settings).and_then(|()| {
            match self.0.sequences.get() {
                Some(sequences) => write(terminal, &sequences.change, limit),
                None => Ok(()),
            }
        });
        self.0.changing.store(0, Ordering::SeqCst);
        result
    }
}

impl Drop for KeyMode {
    fn drop(&mut self) {
        // If this fails, the end of the process tries once more.
        let _ = undo();
    }
}

/// Undoes what is changed in the terminal, if anything is. After a failure it can be
/// tried again.
pub fn undo() -> Result<(), Errno> {
    let changed = CHANGED.load(Ordering::SeqCst);
    // SAFETY: Only the thread with the keyboard frees a mode, and it is the one that
    // undoes it.
    let Some(mode) = (unsafe { changed.as_ref() }) else {
        return Ok(());
    };
    mode.undo(PATIENT)?;
    CHANGED.store(ptr::null_mut(), Ordering::SeqCst);
    // Whoever ends the process announces that before it looks at `CHANGED`. Then either
    // it finds nothing, or this sees the announcement and leaves the memory alone.
    if !ENDING.load(Ordering::SeqCst) {
        // SAFETY: The pointer comes from `Arc::into_raw`, and nobody can find it any more.
        drop(unsafe { Arc::from_raw(changed) });
    }
    Ok(())
}

/// Undoes what is changed in the terminal. For signal handlers and the end of the
/// process, so it does not allocate.
pub fn restore_in_crash() {
    ENDING.store(true, Ordering::SeqCst);
    // SAFETY: After the announcement, nobody frees the mode.
    if let Some(mode) = unsafe { CHANGED.load(Ordering::SeqCst).as_ref() }
        && mode.process == getpid()
    {
        // The thread that this has interrupted will not go on.
        let is_changing = || ![0, this_thread()].contains(&mode.changing.load(Ordering::SeqCst));
        let start = Instant::now();
        while is_changing() && start.elapsed() < LAST_CHANCE {
            thread::sleep(PAUSE);
        }
        let _ = mode.undo(LAST_CHANCE);
    }
}

fn this_thread() -> i32 {
    gettid().as_raw_nonzero().get()
}

impl Mode {
    /// Whether everything that the recorder sets is as it set it.
    fn is_in_force(&self, now: &Termios) -> bool {
        now.input_modes == self.settings.input_modes
            && now.local_modes == self.settings.local_modes
            && OWN_CODES
                .iter()
                .all(|&code| now.special_codes[code] == self.settings.special_codes[code])
    }

    /// Takes back what the recorder has set, unless another job has set that since. Its
    /// other settings stay.
    fn leave_to_others(&self) -> Result<(), Errno> {
        let mut settings = tcgetattr(self.terminal.as_fd())?;
        if !self.is_in_force(&settings) {
            return Ok(());
        }
        settings.input_modes = self.settings_before.input_modes;
        settings.local_modes = self.settings_before.local_modes;
        for code in OWN_CODES {
            settings.special_codes[code] = self.settings_before.special_codes[code];
        }
        tcsetattr(self.terminal.as_fd(), OptionalActions::Now, &settings)
    }

    fn undo(&self, limit: Duration) -> Result<(), Errno> {
        let terminal = self.terminal.as_fd();
        without_job_control(|| {
            let is_ours = has_foreground(terminal) != Ok(false);
            // First, because it never waits.
            let settings = if is_ours {
                tcsetattr(terminal, OptionalActions::Now, &self.settings_before)
            } else {
                self.leave_to_others()
            };
            let sequences = match self.sequences.get() {
                Some(sequences) => write(terminal, &sequences.undo, limit),
                None => Ok(()),
            };
            if is_ours {
                // What was typed was meant for the recorder.
                let _ = tcflush(terminal, QueueSelector::IFlush);
            }
            match settings.and(sequences) {
                // Nothing is left to undo.
                Err(_) if is_closed(terminal) => Ok(()),
                result => result,
            }
        })
    }
}

fn has_foreground(terminal: BorrowedFd<'_>) -> Result<bool, Errno> {
    Ok(tcgetpgrp(terminal)? == getpgrp())
}

/// Also true for a terminal that is closed, unlike `isatty`.
pub fn is_terminal(file: BorrowedFd<'_>) -> bool {
    !matches!(tcgetattr(file), Err(Errno::NOTTY))
}

pub fn is_closed(terminal: BorrowedFd<'_>) -> bool {
    let mut state = [PollFd::from_borrowed_fd(terminal, PollFlags::empty())];
    let now = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    poll(&mut state, Some(&now)).is_ok() && state[0].revents().contains(PollFlags::HUP)
}

/// Fails with [`Errno::TIMEDOUT`] if the terminal does not take everything in time.
fn write(terminal: BorrowedFd<'_>, bytes: &[u8], limit: Duration) -> Result<(), Errno> {
    let start = Instant::now();
    loop {
        match rustix::io::write(terminal, bytes) {
            Ok(length) if length == bytes.len() => return Ok(()),
            // Other output may follow the part that was taken, so all of it is sent
            // again. An escape character ends the sequence before.
            Ok(_) | Err(Errno::AGAIN) => {}
            Err(Errno::INTR) => continue,
            Err(error) => return Err(error),
        }
        if start.elapsed() >= limit {
            return Err(Errno::TIMEDOUT);
        }
        // Waiting for free space is not enough, because only one can write at a time. A
        // program that never stops writing leaves only short gaps.
        thread::sleep(PAUSE);
    }
}

#[cfg(test)]
pub mod tests {
    use std::sync::{Mutex, MutexGuard};

    use rustix::{
        fs::{Mode, OFlags, open},
        io::ioctl_fionread,
        pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
    };

    use super::*;

    /// The process can change only one terminal at a time.
    pub fn terminal() -> (MutexGuard<'static, ()>, OwnedFd, Terminal) {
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
    fn the_end_of_the_process_waits_for_a_change_of_the_terminal() {
        let (_guard, screen, terminal) = terminal();
        let settings = || format!("{:?}", tcgetattr(terminal.as_fd()).unwrap());
        let before = settings();
        fs::fcntl_setfl(&screen, OFlags::NONBLOCK).unwrap();
        for _ in 0..20 {
            let mode = KeyMode::new(&terminal).unwrap();
            mode.use_protocol(0, true);
            while rustix::io::write(terminal.as_fd(), b".").is_ok() {}

            let mut shown = Vec::new();
            thread::scope(|scope| {
                let change = scope.spawn(|| mode.apply(PATIENT));
                while settings() == before {
                    thread::yield_now();
                }
                let end = scope.spawn(restore_in_crash);
                thread::sleep(Duration::from_millis(5));
                // Now that the terminal takes output again, both could write.
                let mut buffer = [0; 4096];
                loop {
                    let is_over = change.is_finished() && end.is_finished();
                    match rustix::io::read(&screen, &mut buffer) {
                        Ok(length) => shown.extend(&buffer[..length]),
                        Err(_) if is_over => break,
                        Err(_) => thread::yield_now(),
                    }
                }
            });
            ENDING.store(false, Ordering::SeqCst);
            assert!(shown.ends_with(b"\x1b[=0u"));
            assert_eq!(settings(), before);
        }
    }
}
