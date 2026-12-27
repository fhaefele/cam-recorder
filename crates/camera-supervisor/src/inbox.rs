use std::{
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    time::Instant,
};

use cam_recorder_camera_protocol::{FromCameras, MonotonicNanos};

use crate::pulses::Pulses;

/// Bounds the memory if the camera process sends without end. While pulses can come it is
/// far more than what arrives until the process gives up a recorder that takes nothing.
const MOST: usize = 1 << 14;

/// Passes messages from the thread that reads them to the recorder.
///
/// Messages are read as soon as they come, so whatever has arrived is in here. Returns the
/// two ends and how far they are. Each end ends the work of the other one when it is
/// dropped.
pub fn inbox() -> (Sender, Receiver, Progress) {
    let shared = Arc::new(Shared {
        state: Mutex::default(),
        changed: Condvar::new(),
    });
    (
        Sender(Arc::clone(&shared)),
        Receiver(Arc::clone(&shared)),
        Progress(shared),
    )
}

/// A message with the time when it was complete.
#[derive(Debug)]
pub struct Arrival {
    pub at: MonotonicNanos,
    /// The same time.
    pub arrived: Instant,
    /// The text says what is wrong with it. Nothing follows then.
    pub message: Result<FromCameras, String>,
}

#[derive(Debug)]
pub struct Sender(Arc<Shared>);

#[derive(Debug)]
pub struct Receiver(Arc<Shared>);

/// What the camera process hears about the recorder.
#[derive(Debug)]
pub struct Progress(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    state: Mutex<State>,
    /// One thread at most waits for it, because the inbox is not empty and full at
    /// the same time.
    changed: Condvar,
}

#[derive(Debug, Default)]
struct State {
    messages: VecDeque<Arrival>,
    /// How many of them are groups.
    groups: usize,
    /// How many messages have arrived.
    arrived: u64,
    /// The highest number that [`Progress::read`] has returned.
    shown: u64,
    pulses: Pulses,
    is_closed: bool,
}

/// Why there is no message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nothing {
    /// None until the given time.
    Yet,
    /// The sender is gone, and everything was taken.
    More,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // Every change is complete before anything can panic.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn close(&self) {
        self.lock().is_closed = true;
        self.changed.notify_one();
    }
}

impl Sender {
    /// Returns false after a wrong message or when nobody takes the messages.
    pub fn send(&self, mut arrival: Arrival) -> bool {
        let mut state = self.0.lock();
        if let Ok(message) = &arrival.message
            && let Err(text) = state.pulses.note(message)
        {
            arrival.message = Err(text.to_owned());
        }
        let last = arrival.message.is_err();
        state.groups += usize::from(is_group(&arrival));
        state.messages.push_back(arrival);
        state.arrived += 1;
        self.0.changed.notify_one();
        while !state.is_closed && state.messages.len() >= MOST {
            let woken = self.0.changed.wait(state);
            state = woken.unwrap_or_else(PoisonError::into_inner);
        }
        !state.is_closed && !last
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl Receiver {
    /// Call this before a request to start a capture is sent.
    pub fn starting(&self) -> u64 {
        self.0.lock().pulses.starting()
    }

    pub fn stopping(&self) {
        self.0.lock().pulses.stopping();
    }

    pub fn delivering(&self) -> Option<u64> {
        self.0.lock().pulses.delivering()
    }

    /// The next message. Returns one that is there also if the time is over.
    pub fn receive(&self, until: Instant) -> Result<Arrival, Nothing> {
        let mut state = self.0.lock();
        loop {
            if let Some(arrival) = state.messages.pop_front() {
                state.groups -= usize::from(is_group(&arrival));
                self.0.changed.notify_one();
                return Ok(arrival);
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

    /// Whether such a message has arrived and was not taken yet. If no more can arrive, the
    /// end of the messages says enough, so this is true as well.
    pub fn has(&self, wanted: impl Fn(&FromCameras) -> bool) -> bool {
        let state = self.0.lock();
        let mut messages = state.messages.iter();
        // Whoever takes a wrong message knows more.
        state.is_closed || messages.any(|arrival| arrival.message.as_ref().is_ok_and(&wanted))
    }
}

impl Receiver {
    /// How many groups wait here.
    pub fn groups(&self) -> usize {
        self.0.lock().groups
    }
}

const fn is_group(arrival: &Arrival) -> bool {
    matches!(arrival.message, Ok(FromCameras::Group(..)))
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl Progress {
    /// How many messages the recorder has read, for the camera process, which ends itself
    /// if this stands still for some seconds.
    ///
    /// While pulses can come these are the messages that were taken. Otherwise the process
    /// could not know that nobody takes its images. At any other time the recorder may be
    /// busy for as long as it likes, so every message counts that has arrived.
    pub fn read(&self) -> u64 {
        let mut state = self.0.lock();
        let read = if state.pulses.may_run() {
            state.arrived - state.messages.len() as u64
        } else {
            state.arrived
        };
        // A number that was shown before stays true.
        state.shown = state.shown.max(read);
        state.shown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arrival(message: FromCameras) -> Arrival {
        Arrival {
            at: MonotonicNanos::now(),
            arrived: Instant::now(),
            message: Ok(message),
        }
    }

    #[test]
    fn a_stale_start_failure_cannot_advance_the_watchdog_past_unread_messages() {
        let (sender, receiver, progress) = inbox();
        let failure = || {
            arrival(FromCameras::Started(
                1,
                Err(cam_recorder_camera_protocol::CameraError::UnsettledBaseline),
            ))
        };
        receiver.starting();
        assert!(sender.send(failure()));
        receiver.receive(Instant::now()).unwrap();
        receiver.starting();
        assert!(sender.send(arrival(FromCameras::Input(2, vec![]))));
        assert!(!sender.send(failure()));
        assert_eq!(progress.read(), 1);
        let input = receiver.receive(Instant::now()).unwrap();
        assert!(matches!(input.message, Ok(FromCameras::Input(2, _))));
        assert!(receiver.receive(Instant::now()).unwrap().message.is_err());
    }

    #[test]
    fn only_what_was_taken_is_progress_while_pulses_can_come() {
        let (sender, receiver, progress) = inbox();
        for _ in 0..3 {
            sender.send(arrival(FromCameras::PoolTaken { handover: 1 }));
        }
        assert_eq!(progress.read(), 3);
        receiver.starting();
        sender.send(arrival(FromCameras::PoolTaken { handover: 1 }));
        // The number does not go back.
        assert_eq!(progress.read(), 3);
        for _ in 0..4 {
            assert_eq!(progress.read(), 3);
            receiver.receive(Instant::now()).unwrap();
        }
        assert_eq!(progress.read(), 4);
    }
}
