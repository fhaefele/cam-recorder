use std::{
    io, mem,
    os::fd::{AsFd, BorrowedFd},
    sync::{
        Arc,
        atomic::AtomicBool,
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use crate::{
    Input, MonotonicNanos, StopCause, StopRequest,
    signals::{
        Claim, Handlers, Pipe, accept_in_this_thread, forward_to_pipe, is_ignored, is_stopping,
        note_stop, refuse_to_suspend, refuse_too_large_files, restore_terminal_in_crash,
        watch_for_continuing,
    },
    terminal::{is_closed, is_terminal, restore_in_crash},
};

/// Turns `SIGINT`, `SIGTERM` and `SIGHUP` into [`Input::Stop`] instead of ending the
/// process, and makes `SIGTSTP` do nothing, because a suspended recorder loses images.
///
/// `SIGXFSZ` does nothing either. A write beyond the limit of the process for the size of a
/// file then fails like one on a full disk, for recordings as well as for the output, and
/// does not end the process.
///
/// Keep it until everything that was recorded is on disk. Once it is dropped, these
/// signals end or suspend the process at once. A program that has told its outcome keeps it
/// with [`keep_until_exit`](Self::keep_until_exit). A [`Keyboard`](crate::Keyboard) keeps it
/// alive too.
///
/// Install it before anything that can take long, because a script that starts the recorder
/// with `&` makes it ignore `SIGINT` until then. Nothing in here waits for a disk or a
/// terminal. [`Step`](crate::Step) is for what does.
///
/// Also install it before other threads start. They inherit that faults are not blocked,
/// without which the terminal would not come back after one.
///
/// `SIGHUP` stays ignored if it was ignored when the program started, as `nohup`
/// does.
#[derive(Debug)]
pub struct StopSignals {
    pub(crate) shared: Arc<Handling>,
}

#[derive(Debug)]
pub(crate) struct Handling {
    pub inputs: Sender<Input>,
    thread: Option<JoinHandle<()>>,
    pipe: &'static Pipe,
    /// Those of a crash are here and not in the keyboard, so that they are there until the
    /// end if the terminal could not be restored when the keyboard was closed.
    _handlers: [Handlers; 5],
    /// Last, because fields are dropped in this order. The next session would take the
    /// handlers of this one for those of a library.
    _claim: Claim,
}

/// How long a program may take to end after it has told its outcome.
const END_LIMIT: Duration = Duration::from_secs(5);

static IS_INSTALLED: AtomicBool = AtomicBool::new(false);

fn claim() -> io::Result<Claim> {
    Claim::new(&IS_INSTALLED, "the recorder already handles signals")
}

impl StopSignals {
    /// The receiver gets the inputs of the signals and of a keyboard that is opened with
    /// them. Keys arrive in the order they were typed, but a signal can overtake a key
    /// from before it. A stop ends the session in either order.
    pub fn install() -> io::Result<(Self, Receiver<Input>)> {
        let claim = claim()?;
        let mut signals = vec![libc::SIGINT, libc::SIGTERM];
        if !is_ignored(libc::SIGHUP)? {
            signals.push(libc::SIGHUP);
        }
        let stdin = io::stdin().as_fd().try_clone_to_owned()?;

        let (inputs, receiver) = mpsc::channel();
        let (pipe, stop) = forward_to_pipe(&signals)?;
        let mut handling = Handling {
            inputs: inputs.clone(),
            thread: None,
            pipe,
            _handlers: [
                stop,
                refuse_to_suspend()?,
                watch_for_continuing()?,
                refuse_too_large_files()?,
                restore_terminal_in_crash()?,
            ],
            _claim: claim,
        };
        let thread = thread::Builder::new()
            .name("stop-signals".into())
            .spawn(move || {
                // `SIGCONT` is for the keyboard.
                signals.push(libc::SIGCONT);
                accept_in_this_thread(&signals);
                forward(pipe, stdin.as_fd(), &inputs);
            })?;
        handling.thread = Some(thread);
        let shared = Arc::new(handling);
        Ok((Self { shared }, receiver))
    }

    /// For the last step of a program, after it has told its outcome. A signal can no longer
    /// change the exit code.
    ///
    /// The program should now end with `exit_code`. Because signals cannot end it any more,
    /// it is ended with that code if something still keeps it for 5 seconds, such as a
    /// library that waits when it is unloaded.
    pub fn keep_until_exit(self, exit_code: u8) {
        let end = thread::Builder::new().name("last-chance".into());
        let end = end.spawn(move || {
            thread::sleep(END_LIMIT);
            restore_in_crash();
            // SAFETY: This runs nothing that could wait.
            unsafe { libc::_exit(exit_code.into()) }
        });
        // Without that thread, the signals have to be able to end the program.
        if end.is_ok() {
            mem::forget(self);
        }
    }

    /// Whether the session should end, for a reason that is in the receiver or on its way
    /// there. A signal counts from the moment its handler has run.
    pub fn is_stopping(&self) -> bool {
        is_stopping()
    }
}

impl Drop for Handling {
    fn drop(&mut self) {
        self.pipe.close();
        if let Some(thread) = self.thread.take() {
            // The thread has nothing to report.
            let _ = thread.join();
        }
    }
}

/// Sends an input and calls `note` if the session should end because of it. The receiver
/// may be gone, if the session has ended.
///
/// Whoever sees a stop that has no reason yet takes it for one of the operator. So an error
/// is sent before it is noted.
pub(crate) fn deliver(inputs: &Sender<Input>, input: Input, note: impl FnOnce()) {
    match input {
        Input::Request(_) => {
            let _ = inputs.send(input);
        }
        Input::Stop(_) => {
            note();
            let _ = inputs.send(input);
        }
        Input::Failed(_) => {
            let _ = inputs.send(input);
            note();
        }
    }
}

/// Returns when the pipe is closed.
fn forward(pipe: &Pipe, stdin: BorrowedFd<'_>, inputs: &Sender<Input>) {
    let mut buffer = [0; 16];
    loop {
        let signals = match pipe.read(&mut buffer) {
            Ok(Some(signals)) => signals,
            Ok(None) => return,
            Err(error) => {
                let error = format!("could not receive signals: {error}");
                deliver(inputs, Input::Failed(io::Error::other(error)), note_stop);
                return;
            }
        };
        let detected = MonotonicNanos::now();
        for &signal in signals {
            let cause = match i32::from(signal) {
                libc::SIGINT => StopCause::CtrlC,
                libc::SIGTERM => StopCause::Sigterm,
                // The kernel and the shell send it when the window is closed.
                _ if is_closed(stdin) && is_terminal(stdin) => StopCause::TerminalClosed,
                _ => StopCause::Sighup,
            };
            let stop = Input::Stop(StopRequest { cause, detected });
            deliver(inputs, stop, note_stop);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signals::current_action;

    #[test]
    fn the_next_session_waits_for_all_handlers_of_the_last() {
        // The last one that is put back.
        let handler = || current_action(libc::SIGRTMAX()).unwrap().sa_sigaction;
        for _ in 0..100 {
            let (session, _inputs) = StopSignals::install().unwrap();
            assert_ne!(handler(), libc::SIG_DFL);
            thread::scope(|scope| {
                let next = scope.spawn(|| {
                    while claim().is_err() {}
                    handler()
                });
                drop(session);
                assert_eq!(next.join().unwrap(), libc::SIG_DFL);
            });
        }
    }

    #[test]
    fn whoever_sees_that_a_session_failed_also_finds_the_reason() {
        let (inputs, receiver) = mpsc::channel();
        let mut found = None;
        let failed = Input::Failed(io::Error::other("a synthetic fault"));
        deliver(&inputs, failed, || found = receiver.try_recv().ok());
        assert!(matches!(found, Some(Input::Failed(_))));
    }

    #[test]
    fn a_pipe_that_fails_is_reported() {
        let (inputs, receiver) = mpsc::channel();
        forward(&Pipe::broken(), io::stdin().as_fd(), &inputs);
        assert!(matches!(receiver.try_recv(), Ok(Input::Failed(_))));
    }
}
