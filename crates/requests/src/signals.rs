//! Signal handlers. Everything that runs inside one is in this module or in
//! [`crate::terminal::restore_in_crash`].

use std::{
    ffi::c_int,
    io, mem,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    ptr,
    sync::{
        Once,
        atomic::{AtomicBool, AtomicPtr, Ordering},
    },
};

use rustix::{
    fs::OFlags,
    pipe::{PipeFlags, pipe_with},
};

use crate::terminal;

const SIGNAL_LIMIT: usize = 65;

static PIPES: [AtomicPtr<Pipe>; SIGNAL_LIMIT] =
    [const { AtomicPtr::new(ptr::null_mut()) }; SIGNAL_LIMIT];

/// What happened on a fault before the terminal had to be restored first.
static BEFORE_CRASH_HANDLER: [AtomicPtr<libc::sigaction>; SIGNAL_LIMIT] =
    [const { AtomicPtr::new(ptr::null_mut()) }; SIGNAL_LIMIT];

/// Never freed, because a handler may still run in another thread when it is
/// replaced, and a closed descriptor could be a recording by then.
#[derive(Debug)]
struct Pipe {
    reader: OwnedFd,
    writer: OwnedFd,
    is_closing: AtomicBool,
}

/// Turns signals into bytes that a thread can wait for.
#[derive(Debug)]
pub struct SignalPipe {
    pipe: &'static Pipe,
    replaced: Vec<Replaced>,
}

/// Tells the reader of a [`SignalPipe`] to end.
#[derive(Clone, Copy, Debug)]
pub struct Closer(&'static Pipe);

/// A signal and what happened on it before.
struct Replaced {
    signal: c_int,
    before: libc::sigaction,
}

impl SignalPipe {
    /// Handles `signals` until the pipe is dropped. Only one pipe can handle a
    /// signal at a time.
    pub fn install(signals: &[c_int]) -> io::Result<Self> {
        let (reader, writer) = pipe_with(PipeFlags::CLOEXEC)?;
        // A handler must not wait. If the pipe is full, the reader has enough to do.
        rustix::fs::fcntl_setfl(&writer, OFlags::NONBLOCK)?;
        let pipe: &'static Pipe = Box::leak(Box::new(Pipe {
            reader,
            writer,
            is_closing: AtomicBool::new(false),
        }));
        let mut installed = Self {
            pipe,
            replaced: Vec::new(),
        };
        for &signal in signals {
            PIPES[signal as usize]
                .compare_exchange(
                    ptr::null_mut(),
                    ptr::from_ref(pipe).cast_mut(),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .map_err(|_| io::Error::other(format!("signal {signal} is already handled")))?;
            // Known before the handler is active, so that a failure undoes it.
            installed.replaced.push(Replaced {
                signal,
                before: current_action(signal)?,
            });
            set_action(
                signal,
                &action(forward as *const () as usize, libc::SA_RESTART),
            )?;
        }
        Ok(installed)
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.pipe.reader.as_fd()
    }

    /// Waits for signals and returns them in the order they arrived, or `None` after
    /// [`Closer::close`].
    pub fn read<'buffer>(
        &self,
        buffer: &'buffer mut [u8; 16],
    ) -> io::Result<Option<&'buffer [u8]>> {
        let length =
            rustix::io::retry_on_intr(|| rustix::io::read(&self.pipe.reader, &mut *buffer))?;
        let is_open = !self.pipe.is_closing.load(Ordering::Acquire);
        Ok(is_open.then_some(&buffer[..length]))
    }

    pub fn closer(&self) -> Closer {
        Closer(self.pipe)
    }

    /// Stops the process as if nobody handled `SIGTSTP`, and returns when it goes
    /// on. The kernel does not stop a process that no shell could continue.
    pub fn suspend_process() -> io::Result<()> {
        let handled = current_action(libc::SIGTSTP)?;
        set_action(libc::SIGTSTP, &action(libc::SIG_DFL, 0))?;
        // SAFETY: `raise` has no requirements.
        unsafe { libc::raise(libc::SIGTSTP) };
        set_action(libc::SIGTSTP, &handled)
    }
}

impl Drop for SignalPipe {
    fn drop(&mut self) {
        for Replaced { signal, before } in &self.replaced {
            // Setting an action that was in force before cannot fail.
            let _ = set_action(*signal, before);
            PIPES[*signal as usize].store(ptr::null_mut(), Ordering::Release);
        }
    }
}

impl Closer {
    pub fn close(self) {
        self.0.is_closing.store(true, Ordering::Release);
        // Only wakes the reader, which a full pipe does as well.
        let _ = rustix::io::write(&self.0.writer, &[0]);
    }
}

impl std::fmt::Debug for Replaced {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "signal {}", self.signal)
    }
}

extern "C" fn forward(signal: c_int) {
    let pipe = PIPES[signal as usize].load(Ordering::Acquire);
    // SAFETY: A pipe is never freed.
    if let Some(pipe) = unsafe { pipe.as_ref() } {
        // rustix calls the kernel directly and leaves `errno` alone.
        let _ = rustix::io::write(&pipe.writer, &[signal as u8]);
    }
}

/// Whether the process was started with `signal` turned off, as `nohup` does.
pub fn is_ignored(signal: c_int) -> io::Result<bool> {
    Ok(current_action(signal)?.sa_sigaction == libc::SIG_IGN)
}

/// Restores the terminal when a signal or `std::process::exit` ends the process
/// without running destructors.
#[derive(Debug)]
pub struct CrashHandlers {
    replaced: Vec<Replaced>,
}

impl CrashHandlers {
    /// Signals that end the process and that nothing else in the recorder handles.
    const SIGNALS: [c_int; 11] = [
        libc::SIGABRT,
        libc::SIGALRM,
        libc::SIGBUS,
        libc::SIGFPE,
        libc::SIGILL,
        libc::SIGQUIT,
        libc::SIGSEGV,
        libc::SIGUSR1,
        libc::SIGUSR2,
        libc::SIGXCPU,
        libc::SIGXFSZ,
    ];

    pub fn install() -> io::Result<Self> {
        static AT_EXIT: Once = Once::new();
        AT_EXIT.call_once(|| {
            // SAFETY: The function does not unwind. A failure to register only
            // leaves out the case of an exit without destructors.
            unsafe { libc::atexit(at_exit) };
        });

        let mut installed = Self {
            replaced: Vec::new(),
        };
        for signal in Self::SIGNALS {
            let before = current_action(signal)?;
            if before.sa_sigaction == libc::SIG_IGN {
                continue;
            }
            // Never freed, because a handler could be about to read it.
            BEFORE_CRASH_HANDLER[signal as usize]
                .store(Box::into_raw(Box::new(before)), Ordering::Release);
            installed.replaced.push(Replaced { signal, before });
            let mut crash = action(
                crash as *const () as usize,
                // Rust gives its threads a second stack to report a full one.
                libc::SA_SIGINFO | libc::SA_ONSTACK,
            );
            // SAFETY: `sa_mask` is a valid signal set.
            unsafe { libc::sigfillset(&mut crash.sa_mask) };
            set_action(signal, &crash)?;
        }
        Ok(installed)
    }
}

impl Drop for CrashHandlers {
    fn drop(&mut self) {
        for Replaced { signal, before } in &self.replaced {
            let _ = set_action(*signal, before);
        }
    }
}

extern "C" fn at_exit() {
    terminal::restore_in_crash();
}

extern "C" fn crash(signal: c_int, info: *mut libc::siginfo_t, _context: *mut libc::c_void) {
    terminal::restore_in_crash();
    let is_fault = matches!(
        signal,
        libc::SIGBUS | libc::SIGFPE | libc::SIGILL | libc::SIGSEGV
    );
    // SAFETY: The kernel passes a valid description to a handler with `SA_SIGINFO`.
    let sent_by_a_process = unsafe { (*info).si_code } <= 0;
    if is_fault && !sent_by_a_process {
        // The fault happens again when this handler returns. Rust's own handler then
        // tells whether a stack was full.
        let before = BEFORE_CRASH_HANDLER[signal as usize].load(Ordering::Acquire);
        // SAFETY: The action was stored before this handler was set and is never freed.
        // `sigaction` may be called in a handler.
        unsafe { libc::sigaction(signal, before, ptr::null_mut()) };
    } else {
        // SAFETY: Both functions may be called in a handler. The signal is blocked until
        // the handler returns, and then ends the process.
        unsafe {
            libc::sigaction(signal, &action(libc::SIG_DFL, 0), ptr::null_mut());
            libc::raise(signal);
        }
    }
}

/// Lets `work` read and change a terminal that belongs to another job. The kernel
/// would stop the whole recorder for that.
pub fn without_job_control<T>(work: impl FnOnce() -> T) -> T {
    struct Mask(libc::sigset_t);
    impl Drop for Mask {
        fn drop(&mut self) {
            // SAFETY: The set was filled by `pthread_sigmask`.
            unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &self.0, ptr::null_mut()) };
        }
    }

    // SAFETY: A signal set is plain data, and `sigemptyset` makes it valid.
    let _mask = unsafe {
        let mut blocked = mem::zeroed();
        libc::sigemptyset(&mut blocked);
        libc::sigaddset(&mut blocked, libc::SIGTTIN);
        libc::sigaddset(&mut blocked, libc::SIGTTOU);
        let mut before = Mask(mem::zeroed());
        libc::pthread_sigmask(libc::SIG_BLOCK, &blocked, &mut before.0);
        before
    };
    work()
}

fn action(handler: libc::sighandler_t, flags: c_int) -> libc::sigaction {
    // SAFETY: Zeros are a valid action without flags, blocked signals or restorer.
    let mut action: libc::sigaction = unsafe { mem::zeroed() };
    action.sa_sigaction = handler;
    action.sa_flags = flags;
    action
}

fn current_action(signal: c_int) -> io::Result<libc::sigaction> {
    let mut current = action(libc::SIG_DFL, 0);
    // SAFETY: Without a new action, `sigaction` only writes to `current`.
    match unsafe { libc::sigaction(signal, ptr::null(), &mut current) } {
        0 => Ok(current),
        _ => Err(io::Error::last_os_error()),
    }
}

fn set_action(signal: c_int, action: &libc::sigaction) -> io::Result<()> {
    // SAFETY: The action is the default, one that was in force before, or one of the
    // handlers in this module. They only call functions that a handler may call.
    match unsafe { libc::sigaction(signal, action, ptr::null_mut()) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}
