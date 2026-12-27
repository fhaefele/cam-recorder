//! Signal handlers. Everything that runs inside one is in this module or in
//! [`crate::terminal::restore_in_crash`].

use std::{
    ffi::{c_int, c_void},
    io, mem,
    os::fd::OwnedFd,
    ptr,
    sync::{
        Once, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use rustix::{
    fs::OFlags,
    io::ioctl_fionread,
    pipe::{PipeFlags, pipe_with},
    process::{Pid, getpid},
};

use crate::terminal;

/// Rust's handler for faults, which runs after the terminal is restored. It is the same one
/// for both signals that have it.
static FAULT_HANDLER: OnceLock<libc::sigaction> = OnceLock::new();

/// Signals that this crate handles, with what happened on them before. Dropping this
/// restores that.
#[derive(Default)]
pub struct Handlers(Vec<(c_int, libc::sigaction)>);

impl Handlers {
    fn replace(&mut self, signal: c_int, action: &libc::sigaction) -> io::Result<()> {
        let before = current_action(signal)?;
        set_action(signal, action)?;
        self.0.push((signal, before));
        Ok(())
    }
}

impl Drop for Handlers {
    fn drop(&mut self) {
        for (signal, before) in self.0.drain(..) {
            // Setting an action that was in force before cannot fail.
            let _ = set_action(signal, &before);
        }
    }
}

impl std::fmt::Debug for Handlers {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let signals = self.0.iter().map(|(signal, _)| signal);
        formatter.debug_list().entries(signals).finish()
    }
}

/// Makes sure that something exists only once in the process, until this is dropped.
#[derive(Debug)]
pub struct Claim(&'static AtomicBool);

impl Claim {
    pub fn new(is_claimed: &'static AtomicBool, taken: &'static str) -> io::Result<Self> {
        match is_claimed.swap(true, Ordering::AcqRel) {
            true => Err(io::Error::other(taken)),
            false => Ok(Self(is_claimed)),
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Brings signals to a thread.
///
/// The process has one, which each session uses again. It is never closed, because a
/// handler may still run in another thread when it is replaced, and a closed descriptor
/// could be a recording by then.
#[derive(Debug)]
pub struct Pipe {
    reader: OwnedFd,
    writer: OwnedFd,
    is_closing: AtomicBool,
    /// A child process without a program of its own has this pipe too.
    process: Pid,
}

static PIPE: OnceLock<Pipe> = OnceLock::new();

/// Whether the session should end. A handler sets it, so it does not depend on any thread.
static IS_STOPPING: AtomicBool = AtomicBool::new(false);

/// Whether the process has continued, perhaps after somebody else used the terminal.
static HAS_CONTINUED: AtomicBool = AtomicBool::new(false);

impl Pipe {
    /// Only for whoever has claimed the signals.
    fn for_session() -> io::Result<&'static Self> {
        let pipe = match PIPE.get() {
            Some(pipe) if pipe.process == getpid() => pipe,
            Some(_) => {
                let error = "a process that was forked after a session cannot begin its own";
                return Err(io::Error::other(error));
            }
            None => {
                let (reader, writer) = pipe_with(PipeFlags::CLOEXEC)?;
                // A handler must not wait. If the pipe is full, the reader has enough to do.
                rustix::fs::fcntl_setfl(&writer, OFlags::NONBLOCK)?;
                PIPE.get_or_init(|| Self::new(reader, writer))
            }
        };
        // What the last session did not read.
        while ioctl_fionread(&pipe.reader)? > 0 {
            rustix::io::read(&pipe.reader, &mut [0; 64])?;
        }
        pipe.is_closing.store(false, Ordering::Release);
        IS_STOPPING.store(false, Ordering::Release);
        Ok(pipe)
    }

    fn new(reader: OwnedFd, writer: OwnedFd) -> Self {
        Self {
            reader,
            writer,
            is_closing: AtomicBool::new(false),
            process: getpid(),
        }
    }

    /// Fails when it is read.
    #[cfg(test)]
    pub fn broken() -> Self {
        let open = || std::fs::OpenOptions::new().write(true).open("/dev/null");
        Self::new(open().unwrap().into(), open().unwrap().into())
    }

    /// Waits for signals and returns them in the order they arrived, or `None` after
    /// [`Self::close`].
    pub fn read<'buffer>(
        &self,
        buffer: &'buffer mut [u8; 16],
    ) -> io::Result<Option<&'buffer [u8]>> {
        let length = rustix::io::retry_on_intr(|| rustix::io::read(&self.reader, &mut *buffer))?;
        let is_open = !self.is_closing.load(Ordering::Acquire);
        Ok(is_open.then_some(&buffer[..length]))
    }

    /// Tells the reader to end.
    pub fn close(&self) {
        self.is_closing.store(true, Ordering::Release);
        // Only wakes the reader, which a full pipe does as well.
        let _ = rustix::io::write(&self.writer, &[0]);
    }
}

/// Notes that the session should end, before its input is on the way.
pub fn note_stop() {
    IS_STOPPING.store(true, Ordering::Release);
}

pub fn is_stopping() -> bool {
    IS_STOPPING.load(Ordering::Acquire)
}

/// Sends `signals` to the pipe. They all mean a stop.
pub fn forward_to_pipe(signals: &[c_int]) -> io::Result<(&'static Pipe, Handlers)> {
    extern "C" fn forward(signal: c_int) {
        if let Some(pipe) = PIPE.get()
            && pipe.process == getpid()
        {
            note_stop();
            // rustix calls the kernel directly and leaves `errno` alone.
            let _ = rustix::io::write(&pipe.writer, &[signal as u8]);
        }
    }

    Ok((Pipe::for_session()?, handle(signals, forward)?))
}

/// Notices when the process continues, for [`has_continued`].
pub fn watch_for_continuing() -> io::Result<Handlers> {
    extern "C" fn note(_signal: c_int) {
        HAS_CONTINUED.store(true, Ordering::Release);
    }

    handle(&[libc::SIGCONT], note)
}

/// Whether the process has continued since the last call.
pub fn has_continued() -> bool {
    HAS_CONTINUED.swap(false, Ordering::AcqRel)
}

fn handle(signals: &[c_int], handler: extern "C" fn(c_int)) -> io::Result<Handlers> {
    let mut handlers = Handlers::default();
    for &signal in signals {
        let action = action(handler as *const () as usize, libc::SA_RESTART);
        handlers.replace(signal, &action)?;
    }
    Ok(handlers)
}

/// Whether the process was started with `signal` turned off, as `nohup` does.
pub fn is_ignored(signal: c_int) -> io::Result<bool> {
    Ok(current_action(signal)?.sa_sigaction == libc::SIG_IGN)
}

/// Makes `SIGTSTP` do nothing. Child processes would inherit an ignored signal, but
/// not a handler.
pub fn refuse_to_suspend() -> io::Result<Handlers> {
    extern "C" fn nothing(_signal: c_int) {}

    if is_ignored(libc::SIGTSTP)? {
        return Ok(Handlers::default());
    }
    handle(&[libc::SIGTSTP], nothing)
}

/// Makes a write fail if it goes beyond the limit of the process for the size of a file, as it
/// does on a full disk. Without this, the kernel ends the process with `SIGXFSZ`.
///
/// For the start of a program, whatever it does. It stays so until the process ends.
pub fn refuse_too_large_files() -> io::Result<()> {
    extern "C" fn nothing(_signal: c_int) {}

    // Whoever ignores or handles it gets the same error. Child processes would inherit an
    // ignored signal, but not a handler.
    if current_action(libc::SIGXFSZ)?.sa_sigaction == libc::SIG_DFL {
        mem::forget(handle(&[libc::SIGXFSZ], nothing)?);
    }
    Ok(())
}

/// Restores the terminal when a signal or `std::process::exit` ends the process
/// without running destructors.
///
/// Signals that somebody ignores or handles stay as they are. The other deadly signals
/// are `SIGKILL`, those of [`StopSignals`](crate::StopSignals), `SIGXFSZ`, for which there is
/// [`refuse_too_large_files`], and 32 and 33, which the C library keeps for itself.
pub fn restore_terminal_in_crash() -> io::Result<Handlers> {
    const SIGNALS: [c_int; 18] = [
        libc::SIGABRT,
        libc::SIGALRM,
        libc::SIGBUS,
        libc::SIGFPE,
        libc::SIGILL,
        libc::SIGIO,
        libc::SIGPIPE,
        libc::SIGPROF,
        libc::SIGPWR,
        libc::SIGQUIT,
        libc::SIGSEGV,
        libc::SIGSTKFLT,
        libc::SIGSYS,
        libc::SIGTRAP,
        libc::SIGUSR1,
        libc::SIGUSR2,
        libc::SIGVTALRM,
        libc::SIGXCPU,
    ];
    // Nothing calls a handler for a fault or an abort while its signal is blocked, as a parent
    // process can leave it. Threads that start later inherit this.
    accept_in_this_thread(&[
        libc::SIGABRT,
        libc::SIGBUS,
        libc::SIGFPE,
        libc::SIGILL,
        libc::SIGSEGV,
        libc::SIGSYS,
        libc::SIGTRAP,
    ]);

    static AT_EXIT: Once = Once::new();
    AT_EXIT.call_once(|| {
        // SAFETY: The function does not unwind. A failure to register only leaves out
        // the case of an exit without destructors.
        unsafe { libc::atexit(at_exit) };
    });

    let mut handlers = Handlers::default();
    // Rust gives its threads a second stack to report a full one.
    let flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
    let mut crash = action(crash as *const () as usize, flags);
    // SAFETY: `sa_mask` is a valid signal set.
    unsafe { libc::sigfillset(&mut crash.sa_mask) };
    for signal in SIGNALS
        .into_iter()
        .chain(libc::SIGRTMIN()..=libc::SIGRTMAX())
    {
        let before = current_action(signal)?;
        if before.sa_sigaction != libc::SIG_DFL {
            if !is_rust_fault_handler(signal, &before) {
                continue;
            }
            FAULT_HANDLER.get_or_init(|| before);
        }
        handlers.replace(signal, &crash)?;
    }
    Ok(handlers)
}

/// Rust handles `SIGSEGV` and `SIGBUS` from the start of every program, to report a full
/// stack, and lets every other fault end the process.
///
/// Its function has no name to compare, so this compares the signal, the flags, and that
/// the function is part of the program and not of a loaded library. Another handler in the
/// program itself with the same flags would be taken for Rust's. It would still run after
/// a fault, but not when a process sends the signal. The recorder contains none.
fn is_rust_fault_handler(signal: c_int, action: &libc::sigaction) -> bool {
    // The C library adds it.
    const SA_RESTORER: c_int = 0x0400_0000;

    matches!(signal, libc::SIGSEGV | libc::SIGBUS)
        && action.sa_flags & !SA_RESTORER == libc::SA_SIGINFO | libc::SA_ONSTACK
        && module_of(action.sa_sigaction) == module_of(crash as *const () as usize)
}

/// Where the program or library with this function was loaded.
fn module_of(function: usize) -> Option<*mut c_void> {
    // SAFETY: Zeros are a valid `Dl_info`, and `dladdr` accepts any address.
    unsafe {
        let mut module: libc::Dl_info = mem::zeroed();
        let is_known = libc::dladdr(function as *const c_void, &mut module) != 0;
        is_known.then_some(module.dli_fbase)
    }
}

extern "C" fn at_exit() {
    terminal::restore_in_crash();
}

extern "C" fn crash(signal: c_int, info: *mut libc::siginfo_t, _context: *mut c_void) {
    terminal::restore_in_crash();
    let is_fault = matches!(
        signal,
        libc::SIGBUS | libc::SIGFPE | libc::SIGILL | libc::SIGSEGV
    );
    // SAFETY: The kernel passes a valid description to a handler with `SA_SIGINFO`.
    let sent_by_a_process = unsafe { (*info).si_code } <= 0;
    let happens_again = is_fault && !sent_by_a_process;

    let default = action(libc::SIG_DFL, 0);
    let has_rust_handler = matches!(signal, libc::SIGSEGV | libc::SIGBUS);
    let next = match FAULT_HANDLER.get() {
        Some(handler) if happens_again && has_rust_handler => handler,
        _ => &default,
    };
    // SAFETY: Both functions may be called in a handler, and the action is the default or
    // was in force before. The signal is blocked until this handler returns.
    unsafe {
        libc::sigaction(signal, next, ptr::null_mut());
        if happens_again {
            // Rust's handler aborts, and its small stack has no room for this one again.
            libc::sigaction(libc::SIGABRT, &default, ptr::null_mut());
        } else {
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

    // SAFETY: A signal set is plain data, and the call fills it.
    let _mask = unsafe {
        let mut before = Mask(mem::zeroed());
        let blocked = signal_set(&[libc::SIGTTIN, libc::SIGTTOU]);
        libc::pthread_sigmask(libc::SIG_BLOCK, &blocked, &mut before.0);
        before
    };
    work()
}

/// Makes sure that `signals` reach the process even if it was started with them blocked.
///
/// For a signal from another process, one thread that takes it is enough.
pub fn accept_in_this_thread(signals: &[c_int]) {
    // SAFETY: The set is valid. The handlers may run in any thread.
    unsafe {
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &signal_set(signals), ptr::null_mut());
    }
}

fn signal_set(signals: &[c_int]) -> libc::sigset_t {
    // SAFETY: A signal set is plain data, and `sigemptyset` makes it valid.
    unsafe {
        let mut set = mem::zeroed();
        libc::sigemptyset(&mut set);
        for &signal in signals {
            libc::sigaddset(&mut set, signal);
        }
        set
    }
}

fn action(handler: libc::sighandler_t, flags: c_int) -> libc::sigaction {
    // SAFETY: Zeros are a valid action without flags, blocked signals or restorer.
    let mut action: libc::sigaction = unsafe { mem::zeroed() };
    action.sa_sigaction = handler;
    action.sa_flags = flags;
    action
}

pub fn current_action(signal: c_int) -> io::Result<libc::sigaction> {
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
