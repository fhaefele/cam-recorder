//! The mode of the terminal that sends the keys, and how it is undone.

use std::{
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
    ptr,
    sync::{
        Arc,
        atomic::{AtomicPtr, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{Mode, OFlags},
    io::Errno,
    termios::{
        LocalModes, OptionalActions, QueueSelector, SpecialCodeIndex, Termios, tcflush, tcgetattr,
        tcgetpgrp, tcsetattr,
    },
};

use crate::{
    csi::{CsiReader, number},
    signals::without_job_control,
};

/// How long a terminal that does not read its input may delay us.
const WRITE_LIMIT: Duration = Duration::from_millis(250);

/// Turns a special character off.
const DISABLED: u8 = 0;

/// Asks for the active features of the keyboard protocol, for the state of
/// bracketed paste, and for the kind of terminal, which every terminal answers.
const QUERY: &[u8] = b"\x1b[?u\x1b[?2004$p\x1b[c";

/// Report keys as sequences instead of control characters, and report repeats and
/// releases.
pub const FEATURES: u32 = 0b11;

/// The control sequences that turn the mode on, repeat it and undo it.
struct Sequences {
    start: &'static [u8],
    again: &'static [u8],
    undo: &'static [u8],
}

const WITH_PASTE: Sequences = Sequences {
    start: b"\x1b[>3u\x1b[?2004h",
    again: b"\x1b[=3u\x1b[?2004h",
    undo: b"\x1b[?2004l\x1b[<u",
};

/// For a terminal that already marked pastes before.
const WITHOUT_PASTE: Sequences = Sequences {
    start: b"\x1b[>3u",
    again: b"\x1b[=3u",
    undo: b"\x1b[<u",
};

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
        let device = rustix::fs::open(
            format!("/proc/self/fd/{}", terminal.as_raw_fd()),
            OFlags::RDWR | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Self(Arc::new(device)))
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }

    pub fn is_in_foreground(&self) -> bool {
        is_in_foreground(self.as_fd())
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
        write(self.as_fd(), bytes, WRITE_LIMIT)
    }
}

/// The terminal delivers keys at once and without showing them. Dropping this
/// restores what was before.
#[derive(Debug)]
pub struct KeyMode {
    terminal: Terminal,
    settings: Termios,
    marks_pastes: bool,
}

/// What brings the terminal back to normal.
struct Undo {
    terminal: Terminal,
    settings: Termios,
    sequences: &'static [u8],
}

/// The one mode that is active, reachable from a signal handler. Whoever takes the
/// pointer out restores the terminal, so it happens once.
static ACTIVE: AtomicPtr<Undo> = AtomicPtr::new(ptr::null_mut());

impl KeyMode {
    /// Fails if a mode is active already.
    pub fn enter(terminal: &Terminal) -> Result<Self, Errno> {
        let before = tcgetattr(terminal.as_fd())?;
        let mut settings = before.clone();
        // Ctrl+C as a control character still makes a signal, in case the terminal
        // falls back to it. Ctrl+Z must not, because it would lose a recording.
        settings.local_modes -= LocalModes::ICANON | LocalModes::ECHO;
        settings.special_codes[SpecialCodeIndex::VMIN] = 1;
        settings.special_codes[SpecialCodeIndex::VTIME] = 0;
        settings.special_codes[SpecialCodeIndex::VSUSP] = DISABLED;

        let undo = Box::into_raw(Box::new(Undo {
            terminal: terminal.clone(),
            settings: before,
            sequences: b"",
        }));
        let activated =
            ACTIVE.compare_exchange(ptr::null_mut(), undo, Ordering::AcqRel, Ordering::Acquire);
        if activated.is_err() {
            // SAFETY: The pointer comes from `Box::into_raw` and was not shared.
            drop(unsafe { Box::from_raw(undo) });
            return Err(Errno::BUSY);
        }
        let mode = Self {
            terminal: terminal.clone(),
            settings,
            marks_pastes: false,
        };
        tcsetattr(terminal.as_fd(), OptionalActions::Now, &mode.settings)?;
        Ok(mode)
    }

    /// Turns on the keyboard protocol. `marks_pastes` tells whether the terminal
    /// marked pastes before, which then stays as it is.
    pub fn start_protocol(&mut self, marks_pastes: bool) -> Result<(), Errno> {
        self.marks_pastes = marks_pastes;
        let active = ACTIVE.load(Ordering::Acquire);
        // SAFETY: While the mode exists, the pointer is valid or a crash took it out.
        // Only the owner of the mode replaces it.
        let Some(before) = (unsafe { active.as_ref() }) else {
            return Err(Errno::CANCELED);
        };
        let undo = Box::into_raw(Box::new(Undo {
            terminal: self.terminal.clone(),
            settings: before.settings.clone(),
            sequences: self.sequences().undo,
        }));
        let replaced = ACTIVE.compare_exchange(active, undo, Ordering::AcqRel, Ordering::Acquire);
        // SAFETY: Both pointers come from `Box::into_raw`. The one that is freed is no
        // longer in `ACTIVE`, and a crash that took the other out keeps it.
        drop(unsafe { Box::from_raw(if replaced.is_ok() { active } else { undo }) });
        replaced.map_err(|_| Errno::CANCELED)?;
        self.terminal.write(self.sequences().start)
    }

    /// Sets everything again after another program may have changed it.
    pub fn repeat(&self) -> Result<(), Errno> {
        tcsetattr(self.terminal.as_fd(), OptionalActions::Now, &self.settings)?;
        self.terminal.write(self.sequences().again)
    }

    /// Restores the terminal. A closed terminal needs nothing.
    pub fn leave(self) -> Result<(), Errno> {
        restore_active()
    }

    fn sequences(&self) -> &'static Sequences {
        if self.marks_pastes {
            &WITHOUT_PASTE
        } else {
            &WITH_PASTE
        }
    }
}

impl Drop for KeyMode {
    fn drop(&mut self) {
        // Nobody is left to tell.
        let _ = restore_active();
    }
}

fn restore_active() -> Result<(), Errno> {
    let undo = ACTIVE.swap(ptr::null_mut(), Ordering::AcqRel);
    if undo.is_null() {
        return Ok(());
    }
    // SAFETY: The pointer comes from `Box::into_raw`, and taking it out of `ACTIVE`
    // made us its only owner.
    unsafe { Box::from_raw(undo) }.restore(WRITE_LIMIT)
}

/// Restores the terminal if a mode is active. For signal handlers and the end of the
/// process: it neither waits nor allocates.
pub fn restore_in_crash() {
    let undo = ACTIVE.swap(ptr::null_mut(), Ordering::AcqRel);
    // SAFETY: As in `restore_active`, but the memory is never freed, because a signal
    // handler must not do that.
    if let Some(undo) = unsafe { undo.as_ref() } {
        let _ = undo.restore(Duration::ZERO);
    }
}

impl Undo {
    fn restore(&self, limit: Duration) -> Result<(), Errno> {
        let terminal = self.terminal.as_fd();
        without_job_control(|| {
            let undone = write(terminal, self.sequences, limit);
            // Another job sets the terminal as it needs it.
            let set = if is_in_foreground(terminal) {
                // What was typed was meant for the recorder.
                let _ = tcflush(terminal, QueueSelector::IFlush);
                tcsetattr(terminal, OptionalActions::Now, &self.settings)
            } else {
                Ok(())
            };
            match undone.and(set) {
                Err(_) if is_closed(terminal) => Ok(()),
                result => result,
            }
        })
    }
}

fn is_in_foreground(terminal: BorrowedFd<'_>) -> bool {
    // A terminal that does not control this process has no jobs to tell apart.
    tcgetpgrp(terminal).map_or(true, |group| group == rustix::process::getpgrp())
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
fn write(terminal: BorrowedFd<'_>, mut bytes: &[u8], limit: Duration) -> Result<(), Errno> {
    let start = Instant::now();
    while !bytes.is_empty() {
        match rustix::io::write(terminal, bytes) {
            Ok(length) => bytes = &bytes[length..],
            Err(Errno::INTR) => {}
            Err(Errno::AGAIN) if start.elapsed() < limit => {
                // Waiting for free space is not enough, because another writer that is
                // stuck also keeps us out.
                thread::sleep(Duration::from_millis(5));
            }
            Err(Errno::AGAIN) => return Err(Errno::TIMEDOUT),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
