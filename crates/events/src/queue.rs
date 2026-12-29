//! Lines on their way to a slow or broken destination.

use std::{
    collections::VecDeque,
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, Instant},
};

/// Where the writer thread puts the lines.
pub(crate) trait Sink: Send + 'static {
    /// Called first, on the writer thread.
    fn start(&mut self) {}

    /// Writes one complete line, including its line end.
    fn write_line(&mut self, line: &[u8]) -> io::Result<()>;

    /// Writes a line that nothing depends on, or leaves it out. `is_late` means
    /// that the queue is being closed and has no more time for it.
    fn write_extra(&mut self, line: &[u8], _is_late: bool) -> io::Result<()> {
        self.write_line(line)
    }

    /// Hears that this many extra lines are missing between the lines before
    /// and after this call.
    fn leave_out(&mut self, _lines: u64) {}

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

#[derive(Clone, Copy)]
pub(crate) struct Limits {
    pub lines: usize,
    pub bytes: usize,
}

/// Extra lines wait in the same queue but never take the room of the others.
const EXTRA: Limits = Limits {
    lines: 1000,
    bytes: 1024 * 1024,
};

/// A bounded queue with a writer thread of its own.
///
/// Offering a line takes a lock that is never held during a write, so the
/// caller waits for no destination. The first line that cannot be accepted
/// ends the queue: the destination gets an unbroken beginning of all offered
/// lines, never a sequence with a hole.
///
/// Only extra lines, which nothing depends on, can be left out. The destination
/// hears where and how many.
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
    waiting: VecDeque<Entry>,
    lines: Waiting,
    extra: Waiting,
    offered: u64,
    written: u64,
    stop: Option<Stop>,
    closing: bool,
    /// When extra lines are no longer written, once the queue is being closed.
    late: Option<Instant>,
    /// The writer thread is done, with the result of [`Sink::finish`].
    ended: Option<Result<(), Arc<io::Error>>>,
}

pub(crate) type OnWritten = Box<dyn FnOnce() + Send + Sync>;

enum Entry {
    Line(Vec<u8>, Option<OnWritten>),
    Extra(Vec<u8>),
    LeftOut(u64),
}

#[derive(Default)]
struct Waiting {
    /// Without the line that is being written.
    lines: usize,
    /// With the line that is being written.
    bytes: usize,
}

impl Waiting {
    fn has_room(&self, line: &[u8], limits: Limits) -> bool {
        self.lines < limits.lines && self.bytes.saturating_add(line.len()) <= limits.bytes
    }

    fn add(&mut self, line: &[u8]) {
        self.lines += 1;
        self.bytes += line.len();
    }
}

/// The state of a queue when it was closed.
pub(crate) struct Closed {
    pub offered: u64,
    pub written: u64,
    /// Excludes the line, if any, already taken by the writer.
    queued: u64,
    pub stop: Option<Stop>,
    /// Nothing if the writer thread was still busy.
    pub finished: Option<Result<(), Arc<io::Error>>>,
}

impl Closed {
    /// How many lines did not arrive and why, or nothing if all of them did.
    pub fn loss(&self) -> Option<String> {
        let reason = match (&self.stop, &self.finished) {
            (Some(Stop::Failed(error)), _) | (None, Some(Err(error))) => error.to_string(),
            (Some(Stop::Full), _) => "the reader was too slow".into(),
            (Some(Stop::Refused), _) => "a line was too long".into(),
            (None, None) if self.written == self.offered => return None,
            (None, None) if self.queued == self.offered - self.written => {
                "the remaining messages were still queued at shutdown".into()
            }
            (None, None) => "the reader did not take the rest in time".into(),
            (None, Some(Ok(()))) => return None,
        };
        let missing = self.offered - self.written;
        Some(format!(
            "{missing} of {} messages are missing: {reason}",
            self.offered
        ))
    }
}

impl State {
    fn leave_out(&mut self, lines: u64) {
        match self.waiting.back_mut() {
            Some(Entry::LeftOut(before)) => *before += lines,
            _ => self.waiting.push_back(Entry::LeftOut(lines)),
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // No code panics while it holds the lock, so the state is consistent.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl LineQueue {
    pub fn start(name: &str, limits: Limits, sink: impl Sink) -> io::Result<Self> {
        let (queue, write) = Self::prepare(limits, sink);
        thread::Builder::new().name(name.into()).spawn(write)?;
        Ok(queue)
    }

    pub fn prepare(limits: Limits, mut sink: impl Sink) -> (Self, impl FnOnce()) {
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            changed: Condvar::new(),
        });
        let writer = Arc::clone(&shared);
        (Self { shared, limits }, move || {
            write_lines(&writer, &mut sink)
        })
    }

    /// The longest line that would be accepted now, unless too many wait.
    pub fn room(&self) -> usize {
        let waiting = self.shared.lock().lines.bytes;
        self.limits.bytes.saturating_sub(waiting)
    }

    pub fn offer(&self, line: Vec<u8>) -> Result<(), Stop> {
        self.offer_with(line, None)
    }

    pub fn offer_with(&self, line: Vec<u8>, written: Option<OnWritten>) -> Result<(), Stop> {
        let mut state = self.shared.lock();
        state.offered += 1;
        if let Some(stop) = &state.stop {
            return Err(stop.clone());
        }
        if !state.lines.has_room(&line, self.limits) {
            state.stop = Some(Stop::Full);
            return Err(Stop::Full);
        }
        state.lines.add(&line);
        state.waiting.push_back(Entry::Line(line, written));
        self.shared.changed.notify_all();
        Ok(())
    }

    /// Offers a line that is left out if too many others wait.
    pub fn offer_extra(&self, line: Vec<u8>) {
        let mut state = self.shared.lock();
        if state.stop.is_some() {
            return;
        }
        if state.extra.has_room(&line, EXTRA) {
            state.extra.add(&line);
            state.waiting.push_back(Entry::Extra(line));
        } else {
            state.leave_out(1);
        }
        self.shared.changed.notify_all();
    }

    /// Tells the destination that extra lines are missing here.
    pub fn leave_out(&self, lines: u64) {
        let mut state = self.shared.lock();
        if state.stop.is_none() {
            state.leave_out(lines);
            self.shared.changed.notify_all();
        }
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

    /// Waits at most `timeout` until every line that was offered is written, and
    /// returns whether that is so.
    pub fn wait(&self, timeout: Duration) -> bool {
        let state = self.shared.lock();
        let offered = state.offered;
        let is_pending = |state: &mut State| state.stop.is_none() && state.written < offered;
        let (state, _) = self
            .shared
            .changed
            .wait_timeout_while(state, timeout, is_pending)
            .unwrap_or_else(PoisonError::into_inner);
        state.written >= offered
    }

    /// Accepts no further line and waits at most `timeout` for the others.
    ///
    /// A writer thread that hangs in the destination is left behind.
    pub fn close(&self, timeout: Duration) -> Closed {
        let mut state = self.shared.lock();
        state.closing = true;
        // The other half is for the lines that matter.
        state.late = Some(Instant::now() + timeout / 2);
        self.shared.changed.notify_all();
        let (state, _) = self
            .shared
            .changed
            .wait_timeout_while(state, timeout, |state| state.ended.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        Closed {
            offered: state.offered,
            written: state.written,
            queued: state.lines.lines as u64,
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
    sink.start();
    let result = loop {
        let mut state = shared.lock();
        while state.waiting.is_empty() && !state.closing {
            state = shared
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        let entry = state.waiting.pop_front();
        match &entry {
            Some(Entry::Line(..)) => state.lines.lines -= 1,
            Some(Entry::Extra(_)) => state.extra.lines -= 1,
            Some(Entry::LeftOut(_)) | None => {}
        }
        let is_late = state.late.is_some_and(|late| Instant::now() >= late);
        drop(state);
        let Some(mut entry) = entry else {
            break contained(|| sink.finish()).map_err(Arc::new);
        };

        let written = contained(|| match &mut entry {
            Entry::Line(line, written) => {
                sink.write_line(line)?;
                if let Some(done) = written.take() {
                    done();
                }
                Ok(())
            }
            Entry::Extra(line) => sink.write_extra(line, is_late),
            Entry::LeftOut(lines) => {
                sink.leave_out(*lines);
                Ok(())
            }
        });
        let mut state = shared.lock();
        match written {
            Ok(()) => match entry {
                Entry::Line(line, _) => {
                    state.written += 1;
                    state.lines.bytes -= line.len();
                    shared.changed.notify_all();
                }
                Entry::Extra(line) => state.extra.bytes -= line.len(),
                Entry::LeftOut(_) => {}
            },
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn closing_before_the_first_write_does_not_blame_the_reader() {
        struct Delayed(mpsc::Receiver<()>);
        impl Sink for Delayed {
            fn start(&mut self) {
                let _ = self.0.recv();
            }

            fn write_line(&mut self, _: &[u8]) -> io::Result<()> {
                Ok(())
            }
        }
        let (release, wait) = mpsc::channel();
        let limits = Limits {
            lines: 1,
            bytes: 32,
        };
        let queue = LineQueue::start("delayed", limits, Delayed(wait)).unwrap();
        queue.offer(b"refusal\n".to_vec()).unwrap();
        let closed = queue.close(Duration::ZERO);
        release.send(()).unwrap();
        assert_eq!(closed.written, 0);
        let loss = closed.loss().unwrap();
        assert!(loss.contains("still queued"), "{loss}");
        assert!(!loss.contains("reader"), "{loss}");
    }
}
