//! Lines on their way to a slow or broken destination.

use std::{
    collections::VecDeque,
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread,
    time::Duration,
};

/// Where the writer thread puts the lines.
pub(crate) trait Sink: Send + 'static {
    /// Writes one complete line, including its line end.
    fn write_line(&mut self, line: &[u8]) -> io::Result<()>;

    /// Called once after the last line, unless writing failed.
    fn finish(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Why no further line is accepted.
#[derive(Clone, Debug)]
pub(crate) enum Stop {
    /// The destination was too slow for the limits of the queue.
    Full,
    /// The caller has a line that it cannot offer.
    Refused,
    Failed(Arc<io::Error>),
}

pub(crate) struct Limits {
    pub lines: usize,
    pub bytes: usize,
}

/// A bounded queue with a writer thread of its own.
///
/// Offering a line takes a lock that is never held during a write, so the
/// caller waits for no destination. The first line that cannot be accepted
/// ends the queue: the destination gets an unbroken beginning of all offered
/// lines, never a sequence with a hole.
pub(crate) struct LineQueue {
    shared: Arc<Shared>,
    limits: Limits,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    waiting: VecDeque<Vec<u8>>,
    /// Bytes of the waiting lines and of the line that is being written.
    bytes: usize,
    offered: u64,
    written: u64,
    stop: Option<Stop>,
    closing: bool,
    /// The writer thread is done, with the result of [`Sink::finish`].
    ended: Option<Result<(), Arc<io::Error>>>,
}

/// The state of a queue when it was closed.
pub(crate) struct Closed {
    pub offered: u64,
    pub written: u64,
    pub stop: Option<Stop>,
    /// Nothing if the writer thread was still busy.
    pub finished: Option<Result<(), Arc<io::Error>>>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // No code panics while it holds the lock, so the state is consistent.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl LineQueue {
    pub fn start(name: &str, limits: Limits, mut sink: impl Sink) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            changed: Condvar::new(),
        });
        let writer = Arc::clone(&shared);
        thread::Builder::new()
            .name(name.into())
            .spawn(move || write_lines(&writer, &mut sink))?;
        Ok(Self { shared, limits })
    }

    pub fn offer(&self, line: Vec<u8>) -> Result<(), Stop> {
        let mut state = self.shared.lock();
        state.offered += 1;
        if let Some(stop) = &state.stop {
            return Err(stop.clone());
        }
        if state.waiting.len() >= self.limits.lines
            || state.bytes.saturating_add(line.len()) > self.limits.bytes
        {
            state.stop = Some(Stop::Full);
            return Err(Stop::Full);
        }
        state.bytes += line.len();
        state.waiting.push_back(line);
        self.shared.changed.notify_all();
        Ok(())
    }

    /// Counts a line that cannot be offered and ends the queue. Returns why the
    /// queue ended, which can be an earlier failure.
    pub fn refuse(&self) -> Stop {
        let mut state = self.shared.lock();
        state.offered += 1;
        state.stop.get_or_insert(Stop::Refused).clone()
    }

    pub fn stop(&self) -> Option<Stop> {
        self.shared.lock().stop.clone()
    }

    /// Accepts no further line and waits at most `timeout` for the others.
    ///
    /// A writer thread that hangs in the destination is left behind.
    pub fn close(self, timeout: Duration) -> Closed {
        let mut state = self.shared.lock();
        state.closing = true;
        self.shared.changed.notify_all();
        let (state, _) = self
            .shared
            .changed
            .wait_timeout_while(state, timeout, |state| state.ended.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        Closed {
            offered: state.offered,
            written: state.written,
            stop: state.stop.clone(),
            finished: state.ended.clone(),
        }
    }
}

impl Drop for LineQueue {
    fn drop(&mut self) {
        self.shared.lock().closing = true;
        self.shared.changed.notify_all();
    }
}

fn write_lines(shared: &Shared, sink: &mut impl Sink) {
    let result = loop {
        let mut state = shared.lock();
        while state.waiting.is_empty() && !state.closing {
            state = shared
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        let Some(line) = state.waiting.pop_front() else {
            drop(state);
            break contained(|| sink.finish()).map_err(Arc::new);
        };
        drop(state);

        let written = contained(|| sink.write_line(&line));
        let mut state = shared.lock();
        match written {
            Ok(()) => {
                state.written += 1;
                state.bytes -= line.len();
            }
            Err(error) => {
                let error = Arc::new(error);
                state.stop = Some(Stop::Failed(Arc::clone(&error)));
                state.waiting.clear();
                break Err(error);
            }
        }
    };
    shared.lock().ended = Some(result);
    shared.changed.notify_all();
}

/// Turns a panic of the destination into an error, so that it ends the queue
/// like one. The destination is not used again after an error.
fn contained(work: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    catch_unwind(AssertUnwindSafe(work))
        .unwrap_or_else(|_| Err(io::Error::other("the writer thread panicked")))
}
