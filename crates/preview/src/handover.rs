//! The way of an image from the recorder to the preview.
//!
//! The recorder lends the preview a whole group. Nothing is copied on its
//! thread. One group at most is lent at any time:
//!
//! 1. The preview wants an image, and the recorder offers the next one that is
//!    due. Until the preview takes it, newer ones replace it.
//! 2. The preview takes it, copies what it needs, and puts it back.
//! 3. The recorder drops it with its next offer.
//!
//! The recorder only ever tries the lock. If the preview holds it at this
//! moment, an image is lost for the preview. The preview has a low priority and
//! can be suspended anywhere, so the recorder must not wait for anything that
//! it holds. For the same reason the preview never drops the last reference to a
//! group, because that takes the lock of the image pool.
//!
//! The recorder does not wake the preview either. That would be a system call,
//! and on a busy computer the recorder can be suspended there for longer than the
//! time between two images. The preview looks for an offer by itself.

use cam_recorder_events::PreviewFailure;
use cam_recorder_images::ImageLease;
use std::{
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, TryLockError,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// How often the preview looks for an offer while it waits for one. Short
/// against the time between two images on the page.
const LOOK_INTERVAL: Duration = Duration::from_millis(2);

/// Nobody looks at the images.
const NOTHING: u8 = 0;
/// The preview waits for an image.
const WANTED: u8 = 1;
/// Somebody wants an image, but the preview works on an earlier one.
const BUSY: u8 = 2;

pub(crate) struct Handover {
    wish: AtomicU8,
    exchange: Mutex<Exchange>,
    /// Tells the recorder without the lock that a group came back.
    has_returned: AtomicBool,
    dropped: AtomicU64,
    failure: OnceLock<String>,
}

#[derive(Default)]
struct Exchange {
    offered: Option<Offered>,
    is_taken: bool,
    returned: Option<ImageLease>,
}

struct Offered {
    images: ImageLease,
    since: Instant,
}

impl Handover {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            wish: AtomicU8::new(NOTHING),
            exchange: Mutex::default(),
            has_returned: AtomicBool::new(false),
            dropped: AtomicU64::new(0),
            failure: OnceLock::new(),
        })
    }

    fn try_lock(&self) -> Option<MutexGuard<'_, Exchange>> {
        match self.exchange.try_lock() {
            Ok(exchange) => Some(exchange),
            Err(TryLockError::Poisoned(exchange)) => Some(exchange.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    /// Only for the preview, because it waits. It does not sleep on the lock, or
    /// the recorder would have to wake it.
    fn lock(&self) -> MutexGuard<'_, Exchange> {
        loop {
            if let Some(exchange) = self.try_lock() {
                return exchange;
            }
            thread::sleep(LOOK_INTERVAL);
        }
    }

    /// Waits for an image. Nothing if `is_stopped`, which is asked again and again.
    pub(crate) fn take(&self, is_stopped: impl Fn() -> bool) -> Option<Borrowed<'_>> {
        self.wish.store(WANTED, Ordering::Relaxed);
        loop {
            if is_stopped() {
                self.want_nothing();
                return None;
            }
            let mut exchange = self.lock();
            if let Some(Offered { images, since }) = exchange.offered.take() {
                exchange.is_taken = true;
                self.wish.store(BUSY, Ordering::Relaxed);
                return Some(Borrowed {
                    handover: self,
                    images: Some(images),
                    since,
                });
            }
            drop(exchange);
            thread::sleep(LOOK_INTERVAL);
        }
    }

    pub(crate) fn want_nothing(&self) {
        self.wish.store(NOTHING, Ordering::Relaxed);
    }

    /// Images that were due while the preview was behind.
    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub(crate) fn count_dropped(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Only the first failure counts.
    pub(crate) fn fail(&self, problem: String) {
        let _ = self.failure.set(problem);
        self.want_nothing();
    }
}

/// A group in the hands of the preview. It goes back when this is dropped.
pub(crate) struct Borrowed<'a> {
    handover: &'a Handover,
    images: Option<ImageLease>,
    /// When the recorder offered it.
    pub(crate) since: Instant,
}

impl Borrowed<'_> {
    pub(crate) fn images(&self) -> &ImageLease {
        self.images.as_ref().expect("only the drop takes it out")
    }
}

impl Drop for Borrowed<'_> {
    fn drop(&mut self) {
        let mut exchange = self.handover.lock();
        exchange.returned = self.images.take();
        exchange.is_taken = false;
        self.handover.has_returned.store(true, Ordering::Relaxed);
    }
}

/// The recorder's end of the preview, for the thread that receives the images.
///
/// No call waits, wakes a thread, allocates memory or copies an image, whatever the preview and
/// its browsers do.
pub struct Feed {
    handover: Arc<Handover>,
    pace: Pace,
    /// So that images count as dropped at the rate of the preview and not at
    /// that of the cameras.
    dropping: Pace,
    is_failure_told: bool,
}

impl Feed {
    pub(crate) fn new(handover: Arc<Handover>, period: Duration) -> Self {
        Self {
            handover,
            pace: Pace::new(period),
            dropping: Pace::new(period),
            is_failure_told: false,
        }
    }

    /// Offers the newest group. The preview borrows it if it needs one now.
    ///
    /// At most one group is borrowed at a time. It is given back by one of the
    /// next calls, by [`Self::withdraw`] or with the feed.
    pub fn offer(&mut self, images: &ImageLease) {
        if self.handover.has_returned.load(Ordering::Relaxed) {
            self.drop_returned();
        }
        let wish = self.handover.wish.load(Ordering::Relaxed);
        if wish == NOTHING {
            return;
        }
        let now = Instant::now();
        if !self.pace.is_due(now) {
            return;
        }
        if wish == WANTED && self.hand_over(images, now) {
            self.pace.advance(now);
        } else if self.dropping.is_due(now) {
            self.dropping.advance(now);
            self.handover.count_dropped();
        }
    }

    fn hand_over(&self, images: &ImageLease, now: Instant) -> bool {
        let Some(mut exchange) = self.handover.try_lock() else {
            return false;
        };
        // One group at most is lent.
        if exchange.is_taken || exchange.returned.is_some() {
            return false;
        }
        let offered = Offered {
            images: images.clone(),
            since: now,
        };
        let older = exchange.offered.replace(offered);
        drop(exchange);
        if older.is_some() {
            self.handover.count_dropped();
        }
        true
    }

    fn drop_returned(&self) {
        let returned = self.handover.try_lock().and_then(|mut exchange| {
            self.handover.has_returned.store(false, Ordering::Relaxed);
            exchange.returned.take()
        });
        // Without the lock of the exchange, because this takes that of the pool.
        drop(returned);
    }

    /// Takes the borrowed images back, for example to free their pool. `false`
    /// means that the preview is copying from them. That takes a few
    /// milliseconds, so ask again. Do not offer images of that pool any more.
    pub fn withdraw(&mut self) -> bool {
        let Some(mut exchange) = self.handover.try_lock() else {
            return false;
        };
        let images = (exchange.offered.take(), exchange.returned.take());
        let is_free = !exchange.is_taken;
        drop(exchange);
        drop(images);
        is_free
    }

    /// The warning event for a preview that ended by itself, once.
    pub fn take_failure(&mut self) -> Option<PreviewFailure> {
        if self.is_failure_told {
            return None;
        }
        let message = self.handover.failure.get()?.clone();
        self.is_failure_told = true;
        Some(PreviewFailure { message })
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.withdraw();
    }
}

/// Lets something happen once per period on average. What is late is not made
/// up for.
struct Pace {
    period: Duration,
    due: Option<Instant>,
}

impl Pace {
    fn new(period: Duration) -> Self {
        Self { period, due: None }
    }

    /// A little early is in time, or images that come at just this rate would
    /// miss every other period.
    fn is_due(&self, now: Instant) -> bool {
        self.due.is_none_or(|due| now + self.period / 10 >= due)
    }

    fn advance(&mut self, now: Instant) {
        let next = self.due.map(|due| due + self.period);
        self.due = next
            .filter(|&next| next > now)
            .or_else(|| now.checked_add(self.period));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many of the images at these times are taken at 30 Hz.
    fn taken(times: impl Iterator<Item = Duration>) -> usize {
        let start = Instant::now();
        let mut pace = Pace::new(Duration::from_secs(1) / 30);
        let mut last = None;
        times
            .map(|time| start + time)
            .filter(|&now| {
                let is_due = pace.is_due(now);
                if is_due {
                    pace.advance(now);
                    let gap = last.map(|last| now - last);
                    assert!(gap.is_none_or(|gap| gap >= Duration::from_millis(15)));
                    last = Some(now);
                }
                is_due
            })
            .count()
    }

    #[test]
    fn the_rate_is_kept_on_average_and_never_made_up_for() {
        let every = |micros: u64| move |index: u64| Duration::from_micros(index * micros);
        // Ten seconds at 200 Hz, at 47 Hz and at just the rate with jitter.
        assert!((300..=301).contains(&taken((0..2000).map(every(5000)))));
        assert!((299..=301).contains(&taken((0..470).map(every(21_277)))));
        let jitter = |index| every(33_334)(index) + Duration::from_micros(index * 7919 % 1500);
        assert_eq!(taken((0..300).map(jitter)), 300);
        // A second without images, then ten that waited, all at once.
        let late = (0..10).map(|index| Duration::from_micros(2_000_000 + index));
        assert_eq!(taken((0..200).map(every(5000)).chain(late)), 31);
    }
}
