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
    signals::{Closer, SignalPipe, is_ignored},
    terminal::is_closed,
};

/// Turns `SIGINT`, `SIGTERM` and `SIGHUP` into [`Input::Stop`] instead of ending the
/// process.
///
/// Keep it until everything that was recorded is on disk, because the signals end
/// the process at once when it is dropped. A [`Keyboard`](crate::Keyboard) keeps it
/// alive too.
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
    closer: Closer,
    thread: Option<JoinHandle<()>>,
}

impl StopSignals {
    /// The receiver gets the inputs of the signals and of a keyboard that is opened
    /// with them, in the order they happened.
    pub fn install() -> io::Result<(Self, Receiver<Input>)> {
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
        let pipe = SignalPipe::install(&signals)?;
        let closer = pipe.closer();
        let sender = inputs.clone();
        let thread = thread::Builder::new()
            .name("stop-signals".into())
            .spawn(move || forward(&pipe, terminal.as_ref(), &sender))?;
        let shared = Arc::new(Handling {
            inputs,
            closer,
            thread: Some(thread),
        });
        Ok((Self { shared }, receiver))
    }
}

impl Drop for Handling {
    fn drop(&mut self) {
        self.closer.close();
        if let Some(thread) = self.thread.take() {
            // The thread has nothing to report.
            let _ = thread.join();
        }
    }
}

fn forward(pipe: &SignalPipe, terminal: Option<&OwnedFd>, inputs: &Sender<Input>) {
    let mut buffer = [0; 16];
    while let Ok(Some(signals)) = pipe.read(&mut buffer) {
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
            // Nobody listens any more if the session has ended.
            let _ = inputs.send(Input::Stop(StopRequest { cause, detected }));
        }
    }
}
