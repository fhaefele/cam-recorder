//! What the messages of the recorder say about it.

use std::time::Instant;

use cam_recorder_camera_protocol::{FromCameras, ToCameras};

use crate::READING_LIMIT;

/// Notices a recorder that has stopped, and one that sends what it must not.
///
/// The recorder says at least once per second how many messages it has read. If
/// nothing arrives any more, the whole recorder has stopped. If the number stays the
/// same although there is more to read, only its reading has.
#[derive(Debug)]
pub struct Contact {
    /// When the last complete message arrived.
    heard: Instant,
    sent: u64,
    read: u64,
    /// Since when the recorder has not read what it could read.
    unread_since: Instant,
    /// Requests without an answer, at most one of each kind.
    open: Vec<Request>,
    startup: Startup,
    /// Whether a request to lower the acknowledgement can have an effect.
    may_lower: bool,
}

/// A survey has to be the first request. No work on the board is allowed
/// between the survey and the recorder's decision.
#[derive(Debug)]
enum Startup {
    Initial,
    WaitingForSurvey,
    Surveyed,
    Refused,
    Ordinary,
}

/// A kind of request that another thread answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Request {
    Open,
    Start,
    Stop,
    ReturnPool,
    PulseAcknowledgement,
    Close,
}

impl Request {
    const fn of(message: &ToCameras) -> Option<Self> {
        match message {
            // The startup state tracks the only possible survey.
            ToCameras::Survey(_) => None,
            ToCameras::Open(_) => Some(Self::Open),
            ToCameras::Start(..) => Some(Self::Start),
            ToCameras::Stop(_) => Some(Self::Stop),
            ToCameras::ReturnPool => Some(Self::ReturnPool),
            ToCameras::PulseAcknowledgement { .. } => Some(Self::PulseAcknowledgement),
            ToCameras::Close => Some(Self::Close),
            // The thread that reads them is done with them before the next one. Of the
            // requests for a boundary only the newest one is kept.
            ToCameras::TakePool { .. }
            | ToCameras::Grants(_)
            | ToCameras::LowerAcknowledgement
            | ToCameras::FindBoundary { .. }
            | ToCameras::Alive { .. } => None,
        }
    }

    const fn answered_by(message: &FromCameras) -> Option<Self> {
        match message {
            FromCameras::Opened(_) => Some(Self::Open),
            FromCameras::Started(..) => Some(Self::Start),
            FromCameras::Stopped(..) => Some(Self::Stop),
            FromCameras::PoolReturned { .. } => Some(Self::ReturnPool),
            FromCameras::AcknowledgementRaised(_) => Some(Self::PulseAcknowledgement),
            _ => None,
        }
    }
}

impl Contact {
    pub const fn new(now: Instant) -> Self {
        Self {
            heard: now,
            sent: 0,
            read: 0,
            unread_since: now,
            open: Vec::new(),
            startup: Startup::Initial,
            may_lower: false,
        }
    }

    /// Whether a request to stop has no answer yet.
    pub fn is_stopping(&self) -> bool {
        self.open.contains(&Request::Stop)
    }

    pub fn is_closing(&self) -> bool {
        self.open.contains(&Request::Close)
    }

    /// Call this before the recorder can read the message.
    pub fn sending(&mut self, message: &FromCameras, now: Instant) {
        if self.read == self.sent {
            self.unread_since = now;
        }
        self.sent += 1;
        if let FromCameras::Surveyed(result) = message {
            self.startup = if result.is_ok() {
                Startup::Surveyed
            } else {
                Startup::Refused
            };
        }
        let answered = Request::answered_by(message);
        self.open.retain(|&request| Some(request) != answered);
    }

    /// A complete message has arrived. Returns whether it has to be handled, or what
    /// is wrong with it.
    pub fn received(&mut self, message: &ToCameras, now: Instant) -> Result<bool, &'static str> {
        self.heard = now;
        match (&self.startup, message) {
            (_, ToCameras::Alive { .. } | ToCameras::Close) => {}
            (Startup::Initial, ToCameras::Survey(_)) => self.startup = Startup::WaitingForSurvey,
            (_, ToCameras::Survey(_)) => return Err("a survey must be the first request"),
            (Startup::Initial, _) | (Startup::Surveyed, ToCameras::Open(_)) => {
                self.startup = Startup::Ordinary;
            }
            (Startup::Ordinary, _) => {}
            _ => return Err("only a successful survey can be followed by Open"),
        }
        if let Some(request) = Request::of(message) {
            // Otherwise the requests that wait could fill the memory.
            if self.open.contains(&request) {
                return Err("a request arrived again before its answer");
            }
            self.open.push(request);
        }
        match *message {
            ToCameras::Alive { read } => {
                if read < self.read || read > self.sent {
                    return Err("the recorder counts its messages wrongly");
                }
                if read > self.read {
                    self.read = read;
                    self.unread_since = now;
                }
                Ok(false)
            }
            ToCameras::PulseAcknowledgement { .. } => {
                self.may_lower = true;
                Ok(true)
            }
            // The first one ends the pulse, and more of them do nothing.
            ToCameras::LowerAcknowledgement => Ok(std::mem::take(&mut self.may_lower)),
            _ => Ok(true),
        }
    }

    /// The memory of a pool was received and mapped after its message.
    pub fn received_pool(&mut self, now: Instant) {
        self.heard = now;
    }

    pub fn has_stopped(&self, now: Instant) -> bool {
        let since = |then| now.saturating_duration_since(then) > READING_LIMIT;
        since(self.heard) || (self.read < self.sent && since(self.unread_since))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cam_recorder_camera_protocol::{CameraError, SwitchError};

    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    /// Lets the recorder say every second for `seconds` that it has read `read`, while
    /// a message is sent every `sending` seconds.
    fn stops_after(seconds: u32, sending: u32, read: impl Fn(u32) -> u64) -> Option<u32> {
        let begin = Instant::now();
        let mut contact = Contact::new(begin);
        (1..=seconds).find(|&second| {
            let now = begin + second * SECOND;
            if second.is_multiple_of(sending) {
                contact.sending(&FromCameras::PoolTaken { handover: 1 }, now);
            }
            let alive = ToCameras::Alive { read: read(second) };
            assert_eq!(contact.received(&alive, now), Ok(false));
            contact.has_stopped(now)
        })
    }

    #[test]
    fn a_recorder_that_reads_everything_is_never_given_up() {
        assert_eq!(stops_after(300, 1, |second| second.into()), None);
        // It is always one message behind, or there is hardly anything to read.
        assert_eq!(stops_after(300, 1, |second| (second - 1).into()), None);
        assert_eq!(stops_after(300, 40, |second| (second / 40).into()), None);
        assert_eq!(
            stops_after(300, 40, |second| ((second - 1) / 40).into()),
            None
        );
    }

    /// The time counts from the first message that it did not read.
    #[test]
    fn a_recorder_that_lives_and_does_not_read_is_given_up() {
        assert_eq!(stops_after(300, 40, |_| 0), Some(51));
        assert_eq!(
            stops_after(300, 1, |second| second.min(20).into()),
            Some(32)
        );
    }

    #[test]
    fn a_recorder_that_says_nothing_is_given_up() {
        let begin = Instant::now();
        let mut contact = Contact::new(begin);
        assert!(!contact.has_stopped(begin + 10 * SECOND));
        assert!(contact.has_stopped(begin + 11 * SECOND));
        let heard = begin + 9 * SECOND;
        assert_eq!(contact.received(&ToCameras::ReturnPool, heard), Ok(true));
        assert!(!contact.has_stopped(begin + 19 * SECOND));
        assert!(contact.has_stopped(begin + 20 * SECOND));
    }

    #[test]
    fn a_wrong_count_is_an_error() {
        let now = Instant::now();
        let mut contact = Contact::new(now);
        for _ in 0..3 {
            contact.sending(&FromCameras::PoolTaken { handover: 1 }, now);
        }
        let mut alive = |read| contact.received(&ToCameras::Alive { read }, now);
        assert!(alive(4).is_err());
        assert!(alive(2).is_ok() && alive(2).is_ok() && alive(3).is_ok());
        assert!(alive(2).is_err());
    }

    #[test]
    fn only_the_first_request_to_lower_a_pulse_is_handled() {
        let now = Instant::now();
        let mut contact = Contact::new(now);
        let pulse = ToCameras::PulseAcknowledgement { length: SECOND };
        let lower = ToCameras::LowerAcknowledgement;
        let raised = FromCameras::AcknowledgementRaised(Err(SwitchError {
            error: CameraError::NotPossibleNow("no".to_owned()),
            timing: None,
        }));
        assert_eq!(contact.received(&lower, now), Ok(false));
        for _ in 0..2 {
            assert_eq!(contact.received(&pulse, now), Ok(true));
            assert_eq!(contact.received(&lower, now), Ok(true));
            assert_eq!(contact.received(&lower, now), Ok(false));
            contact.sending(&raised, now);
        }
    }
}
