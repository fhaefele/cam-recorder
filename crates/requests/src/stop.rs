use std::{
    io::{self, IsTerminal},
    os::fd::{AsFd, OwnedFd},
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, JoinHandle},
};

use crate::{
    Input, MonotonicNanos, StopCause, StopRequest,
    signals::{
        Handlers, Installed, Pipe, SignalPipe, accept_in_this_thread, is_ignored,
        refuse_to_suspend, restore_terminal_in_crash,
    },
    terminal::is_closed,
};

/// Turns `SIGINT`, `SIGTERM` and `SIGHUP` into [`Input::Stop`] instead of ending the
/// process, and makes `SIGTSTP` do nothing, because a suspended recorder loses images.
///
/// Keep it until everything that was recorded is on disk. Once it is dropped, these
/// signals end or suspend the process at once. A [`Keyboard`](crate::Keyboard) keeps it
/// alive too.
///
/// Install it before other threads start. They inherit that faults are not blocked, without
/// which the terminal would not come back after one.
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
    signals: SignalPipe,
    _no_suspension: Handlers,
    /// Here and not in the keyboard, so that they are there until the end if the
    /// terminal could not be restored when the keyboard was closed.
    _crash: Handlers,
    /// Last, because fields are dropped in this order.
    _installed: Installed,
}

impl StopSignals {
    /// The receiver gets the inputs of the signals and of a keyboard that is opened with
    /// them. Keys arrive in the order they were typed, but a signal can overtake a key
    /// from before it. A stop ends the session in either order.
    pub fn install() -> io::Result<(Self, Receiver<Input>)> {
        let installed = Installed::claim()?;
        let mut signals = vec![libc::SIGINT, libc::SIGTERM];
        if !is_ignored(libc::SIGHUP)? {
            signals.push(libc::SIGHUP);
        }
        let stdin = io::stdin();
        let terminal = stdin
            .is_terminal()
            .then(|| stdin.as_fd().try_clone_to_owned())
            .transpose()?;

        let (inputs, receiver) = mpsc::channel();
        let mut handling = Handling {
            inputs: inputs.clone(),
            thread: None,
            signals: SignalPipe::install(&signals)?,
            _no_suspension: refuse_to_suspend()?,
            _crash: restore_terminal_in_crash()?,
            _installed: installed,
        };
        let pipe = handling.signals.pipe;
        let thread = thread::Builder::new()
            .name("stop-signals".into())
            .spawn(move || {
                // `SIGCONT` is for the keyboard.
                signals.push(libc::SIGCONT);
                accept_in_this_thread(&signals);
                forward(pipe, terminal.as_ref(), &inputs);
            })?;
        handling.thread = Some(thread);
        let shared = Arc::new(handling);
        Ok((Self { shared }, receiver))
    }
}

impl Drop for Handling {
    fn drop(&mut self) {
        self.signals.pipe.close();
        if let Some(thread) = self.thread.take() {
            // The thread has nothing to report.
            let _ = thread.join();
        }
    }
}

/// Returns when the pipe is closed. The receiver may be gone, if the session has ended.
fn forward(pipe: &Pipe, terminal: Option<&OwnedFd>, inputs: &Sender<Input>) {
    let mut buffer = [0; 16];
    loop {
        let signals = match pipe.read(&mut buffer) {
            Ok(Some(signals)) => signals,
            Ok(None) => return,
            Err(error) => {
                let error = format!("could not receive signals: {error}");
                let _ = inputs.send(Input::Failed(io::Error::other(error)));
                return;
            }
        };
        let detected = MonotonicNanos::now();
        for &signal in signals {
            let cause = match i32::from(signal) {
                libc::SIGINT => StopCause::CtrlC,
                libc::SIGTERM => StopCause::Sigterm,
                // The kernel and the shell send it when the window is closed.
                _ if terminal.is_some_and(|terminal| is_closed(terminal.as_fd())) => {
                    StopCause::TerminalClosed
                }
                _ => StopCause::Sighup,
            };
            let _ = inputs.send(Input::Stop(StopRequest { cause, detected }));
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
                    while Installed::claim().is_err() {}
                    handler()
                });
                drop(session);
                assert_eq!(next.join().unwrap(), libc::SIG_DFL);
            });
        }
    }

    #[test]
    fn a_pipe_that_fails_is_reported() {
        let (inputs, receiver) = mpsc::channel();
        forward(Pipe::broken(), None, &inputs);
        assert!(matches!(receiver.try_recv(), Ok(Input::Failed(_))));
    }
}
