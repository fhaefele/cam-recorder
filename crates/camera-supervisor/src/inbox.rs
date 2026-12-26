use std::{
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

/// How old the first message may get during a capture before no more are read.
///
/// The camera process ends itself if nobody reads for some seconds. It could not
/// know that nobody takes its images if a thread read on for the recorder. Without a
/// capture the recorder may be busy for as long as it likes.
const OLDEST: Duration = Duration::from_secs(1);
/// Bounds the memory if the camera process sends without end. Far more than what
/// arrives within [`OLDEST`].
const MOST: usize = 1 << 14;

/// Passes messages from the thread that reads them to the recorder.
///
/// Returns the two ends. Each of them ends the work of the other one when it is
/// dropped.
pub fn inbox<T>() -> (Sender<T>, Receiver<T>) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            messages: VecDeque::new(),
            is_closed: false,
            is_capturing: false,
        }),
        changed: Condvar::new(),
    });
    (Sender(Arc::clone(&shared)), Receiver(shared))
}

#[derive(Debug)]
pub struct Sender<T>(Arc<Shared<T>>);

#[derive(Debug)]
pub struct Receiver<T>(Arc<Shared<T>>);

#[derive(Debug)]
struct Shared<T> {
    state: Mutex<State<T>>,
    /// One thread at most waits for it, because the inbox is not empty and full at
    /// the same time.
    changed: Condvar,
}

#[derive(Debug)]
struct State<T> {
    messages: VecDeque<(Instant, T)>,
    is_closed: bool,
    /// Whether [`OLDEST`] applies.
    is_capturing: bool,
}

/// Why there is no message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nothing {
    /// None until the given time.
    Yet,
    /// The sender is gone, and everything was taken.
    More,
}

impl<T> Shared<T> {
    fn lock(&self) -> MutexGuard<'_, State<T>> {
        // Every change is complete before anything can panic.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_capturing(&self, is_capturing: bool) {
        self.lock().is_capturing = is_capturing;
        self.changed.notify_one();
    }

    fn close(&self) {
        self.lock().is_closed = true;
        self.changed.notify_one();
    }
}

impl<T> Sender<T> {
    /// Returns when the next message may be read, or `false` if nobody takes it.
    pub fn send(&self, message: T) -> bool {
        let mut state = self.0.lock();
        state.messages.push_back((Instant::now(), message));
        self.0.changed.notify_one();
        while !state.is_closed
            && let Some((added, _)) = state.messages.front()
            && ((state.is_capturing && added.elapsed() > OLDEST) || state.messages.len() >= MOST)
        {
            let woken = self.0.changed.wait(state);
            state = woken.unwrap_or_else(PoisonError::into_inner);
        }
        !state.is_closed
    }
}

impl<T> Sender<T> {
    /// No more images come from the capture.
    pub fn capture_has_ended(&self) {
        self.0.set_capturing(false);
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl<T> Receiver<T> {
    /// Says whether the recorder has to take the messages promptly from now on.
    pub fn set_capturing(&self, is_capturing: bool) {
        self.0.set_capturing(is_capturing);
    }

    /// The next message. Returns one that is there also if the time is over.
    pub fn receive(&self, until: Instant) -> Result<T, Nothing> {
        let mut state = self.0.lock();
        loop {
            if let Some((_, message)) = state.messages.pop_front() {
                self.0.changed.notify_one();
                return Ok(message);
            }
            if state.is_closed {
                return Err(Nothing::More);
            }
            let rest = until.saturating_duration_since(Instant::now());
            if rest.is_zero() {
                return Err(Nothing::Yet);
            }
            let woken = self.0.changed.wait_timeout(state, rest);
            state = woken.unwrap_or_else(PoisonError::into_inner).0;
        }
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        self.0.close();
    }
}
