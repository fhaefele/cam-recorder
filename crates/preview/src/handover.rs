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
//! group, because that takes the lock of the image pool. Only when the recorder
//! has dropped its feed is nobody else left to do that.
//!
//! The recorder does not wake the preview either. That would be a system call,
//! and on a busy computer the recorder can be suspended there for longer than the
//! time between two images. The preview looks for an offer by itself.

use crate::Generation;
use cam_recorder_events::PreviewFailure;
use cam_recorder_images::{ImageLease, LeaseIdentity};
use std::{
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, TryLockError, Weak,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// How often the preview looks for an offer while it waits for one. Short
/// against the time between two images on the page. Tests look all the time, so
/// that both ends meet as often as possible.
const LOOK_INTERVAL: Duration = Duration::from_millis(if cfg!(test) { 0 } else { 2 });

/// Nobody looks at the images.
const NOTHING: u8 = 0;
/// The preview waits for an image.
const WANTED: u8 = 1;
/// Somebody wants an image, but the preview works on an earlier one.
const BUSY: u8 = 2;

pub(crate) struct Handover {
    wish: AtomicU8,
    generation: AtomicU64,
    /// Owned by the feed, and by the preview only while it looks into it. So what
    /// is in it is given back with the feed, whatever the preview does then.
    exchange: Weak<Mutex<Exchange>>,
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
    generation: Generation,
    images: ImageLease,
    since: Instant,
    capture_rate_hz: Option<f64>,
}

/// `None` if the other end uses it at this moment.
fn try_lock(exchange: &Mutex<Exchange>) -> Option<MutexGuard<'_, Exchange>> {
    match exchange.try_lock() {
        Ok(exchange) => Some(exchange),
        Err(TryLockError::Poisoned(exchange)) => Some(exchange.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// Only for the preview, because it waits. It does not sleep on the lock, or the
/// recorder would have to wake it.
fn lock(exchange: &Mutex<Exchange>) -> MutexGuard<'_, Exchange> {
    loop {
        if let Some(exchange) = try_lock(exchange) {
            return exchange;
        }
        thread::sleep(LOOK_INTERVAL);
    }
}

/// Both ends. The feed offers at most one group per `period`.
pub(crate) fn channel(period: Duration) -> (Feed, Arc<Handover>) {
    let exchange = Arc::default();
    let handover = Arc::new(Handover {
        wish: AtomicU8::new(NOTHING),
        generation: AtomicU64::new(Generation::INITIAL.0),
        exchange: Arc::downgrade(&exchange),
        has_returned: AtomicBool::new(false),
        dropped: AtomicU64::new(0),
        failure: OnceLock::new(),
    });
    let feed = Feed {
        handover: Arc::clone(&handover),
        exchange,
        capture: None,
        is_lent: false,
        pace: Pace::new(period),
        dropping: Pace::new(period),
        is_failure_told: false,
    };
    (feed, handover)
}

impl Handover {
    pub(crate) fn switch_to(&self, generation: Generation) {
        self.generation.store(generation.0, Ordering::Relaxed);
    }

    /// Waits for an image. Nothing if `is_stopped`, which is asked again and again.
    pub(crate) fn take(&self, is_stopped: impl Fn() -> bool) -> Option<Borrowed<'_>> {
        self.wish.store(WANTED, Ordering::Relaxed);
        loop {
            if is_stopped() {
                self.want_nothing();
                return None;
            }
            let offered = self.exchange.upgrade().and_then(|exchange| {
                let mut exchange = lock(&exchange);
                let offered = exchange.offered.take()?;
                exchange.is_taken = true;
                Some(offered)
            });
            if let Some(Offered {
                images,
                since,
                capture_rate_hz,
                generation,
            }) = offered
            {
                self.wish.store(BUSY, Ordering::Relaxed);
                return Some(Borrowed {
                    handover: self,
                    generation,
                    images: Some(images),
                    since,
                    capture_rate_hz,
                });
            }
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
    /// When the camera process finished copying it.
    pub(crate) since: Instant,
    pub(crate) capture_rate_hz: Option<f64>,
    pub(crate) generation: Generation,
}

impl Borrowed<'_> {
    pub(crate) fn images(&self) -> &ImageLease {
        self.images.as_ref().expect("only the drop takes it out")
    }
}

impl Drop for Borrowed<'_> {
    fn drop(&mut self) {
        // Without a feed, the images are given back right here.
        let Some(exchange) = self.handover.exchange.upgrade() else {
            return;
        };
        let mut exchange = lock(&exchange);
        exchange.returned = self.images.take();
        exchange.is_taken = false;
        self.handover.has_returned.store(true, Ordering::Relaxed);
    }
}

/// Average at least half a second and two intervals. Allow a second
/// between groups plus some jitter, so a 1 Hz camera can still be measured.
const MIN_SPAN: Duration = Duration::from_millis(500);
const MAX_INTERVAL: Duration = Duration::from_millis(1250);

/// Completed camera groups per second, measured between copy timestamps.
/// Only the identity of the last group survives an offer.
struct Capture {
    generation: Generation,
    last: LeaseIdentity,
    latest: Instant,
    start: Instant,
    intervals: u64,
    rate: Option<f64>,
}

/// The recorder's end of the preview, for the thread that receives the images.
///
/// No call waits, wakes a thread, allocates memory or copies an image, whatever the preview and
/// its browsers do.
pub struct Feed {
    handover: Arc<Handover>,
    exchange: Arc<Mutex<Exchange>>,
    capture: Option<Capture>,
    /// A group was offered and did not certainly come back since.
    is_lent: bool,
    pace: Pace,
    /// So that images count as dropped at the rate of the preview and not at
    /// that of the cameras.
    dropping: Pace,
    is_failure_told: bool,
}

impl Feed {
    /// Offers the newest group of the initial acquisition. The preview borrows it if it needs one now.
    ///
    /// At most one group is borrowed at a time. It is given back by one of the
    /// next calls, by [`Self::withdraw`] or with the feed.
    pub fn offer(&mut self, images: &ImageLease) {
        self.offer_since(images, Instant::now());
    }

    /// Like [`Self::offer`] for images copied at `since`. The time spent in
    /// transit counts towards the age on the page, but not the preview rate.
    pub fn offer_since(&mut self, images: &ImageLease, since: Instant) {
        self.offer_for(Generation::INITIAL, images, since);
    }

    /// Use the generation and copy time of the acquisition that produced these images.
    /// Offer groups in order, preserving the original timestamp on repeated offers.
    pub fn offer_for(&mut self, generation: Generation, images: &ImageLease, since: Instant) {
        if generation.0 != self.handover.generation.load(Ordering::Relaxed) {
            // An old offer can collect a return but must not withdraw a newer offer.
            self.collect_returned();
            return;
        }
        // The source rate includes groups nobody requested or had time to see.
        let capture_rate_hz = self.measure(generation, images, since);
        let wish = self.handover.wish.load(Ordering::Relaxed);
        if wish == NOTHING {
            if self.is_lent {
                self.withdraw();
            }
            return;
        }
        let now = Instant::now();
        let due = self.pace.is_due(now);
        if due && wish == WANTED {
            if self.hand_over(generation, images, since, capture_rate_hz) {
                self.pace.advance(now);
                return;
            }
        } else {
            self.collect_returned();
        }
        if due && self.dropping.is_due(now) {
            self.dropping.advance(now);
            self.handover.count_dropped();
        }
    }

    fn measure(
        &mut self,
        generation: Generation,
        images: &ImageLease,
        since: Instant,
    ) -> Option<f64> {
        let identity = images.identity();
        if let Some(window) = &mut self.capture
            && generation == window.generation
        {
            // A re-offer for another view is not a new group. This also
            // excludes older images after a more recent copy has arrived.
            if identity == window.last || since <= window.latest {
                return None;
            }
            let gap = since - window.latest;
            if gap <= MAX_INTERVAL {
                // A slow group can be on time. If the gap instead spans more
                // than two expected periods or follows a burst, discard the
                // faster samples and start with just this interval.
                if gap >= MIN_SPAN
                    && (window.intervals > 1
                        || window
                            .rate
                            .is_some_and(|rate| gap.as_secs_f64() * rate > 2.0))
                {
                    window.start = window.latest;
                    window.intervals = 0;
                    window.rate = None;
                }
                window.last = identity;
                window.latest = since;
                window.intervals += 1;
                let span = since - window.start;
                if window.intervals >= 2 && span >= MIN_SPAN {
                    window.rate = Some(window.intervals as f64 / span.as_secs_f64());
                    window.start = since;
                    window.intervals = 0;
                }
                return window.rate;
            }
        }
        self.capture = Some(Capture {
            generation,
            last: identity,
            latest: since,
            start: since,
            intervals: 0,
            rate: None,
        });
        None
    }

    fn hand_over(
        &mut self,
        generation: Generation,
        images: &ImageLease,
        since: Instant,
        capture_rate_hz: Option<f64>,
    ) -> bool {
        let Some(mut exchange) = try_lock(&self.exchange) else {
            return false;
        };
        if exchange.is_taken {
            return false;
        }
        // Collect the last return and offer the next group under the same lock.
        // Release the old images outside it, because that can lock the pool.
        let returned = exchange.returned.take();
        self.handover.has_returned.store(false, Ordering::Relaxed);
        let older = exchange.offered.replace(Offered {
            generation,
            images: images.clone(),
            since,
            capture_rate_hz,
        });
        self.is_lent = true;
        drop(exchange);
        drop(returned);
        if older.is_some() {
            self.handover.count_dropped();
        }
        true
    }

    fn collect_returned(&mut self) {
        if self.handover.has_returned.load(Ordering::Relaxed)
            && let Some(mut exchange) = try_lock(&self.exchange)
        {
            self.handover.has_returned.store(false, Ordering::Relaxed);
            let returned = exchange.returned.take();
            self.is_lent = exchange.is_taken || exchange.offered.is_some();
            drop(exchange);
            drop(returned);
        }
    }

    /// Takes the borrowed images back, for example to free their pool. `false`
    /// means a copy or brief lock contention prevented a confirmed return.
    /// Ask again. Once confirmed, the return holds until the next offer.
    pub fn withdraw(&mut self) -> bool {
        // Only this feed can lend another group. An idle worker polling
        // the exchange during a camera restart cannot undo a return.
        if !self.is_lent {
            return true;
        }
        let Some(mut exchange) = try_lock(&self.exchange) else {
            return false;
        };
        self.handover.has_returned.store(false, Ordering::Relaxed);
        let images = (exchange.offered.take(), exchange.returned.take());
        let is_free = !exchange.is_taken;
        drop(exchange);
        drop(images);
        self.is_lent = !is_free;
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
    use crate::simulation::{Cameras, settings};
    use cam_recorder_model::PixelFormat;
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

    fn cameras(slots: u32) -> Cameras {
        let settings = settings(&[(1, 16, 8, 0), (2, 16, 8, 0)], PixelFormat::Mono8, 200, "");
        Cameras::new(&settings, slots)
    }

    #[test]
    fn capture_rate_counts_new_groups_before_demand_and_preview_throttling() {
        let source = cameras(3);
        let (mut feed, handover) = channel(Duration::from_secs(10));
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let fresh = || source.group(|_, _, _| 7).unwrap();
        // No viewer for the first half, then a preview busy with another image.
        for n in 0..50 {
            if n == 25 {
                handover.wish.store(BUSY, Ordering::Relaxed);
            }
            let images = fresh();
            feed.offer_since(&images, at(10 * n));
            feed.offer_since(&images.clone(), at(10 * n + 4));
            feed.offer_since(&fresh(), at(10 * n));
        }
        assert_eq!(source.pool.usage().retained, 0);
        handover.wish.store(WANTED, Ordering::Relaxed);
        feed.offer_since(&fresh(), at(500));
        assert_eq!(
            handover.take(|| false).unwrap().capture_rate_hz,
            Some(100.0)
        );
        // Not yet due for the preview. Copy times still determine the next rate.
        for n in 1..=25 {
            feed.offer_since(&fresh(), at(500 + n * 20));
        }
        assert_eq!(feed.capture.as_ref().unwrap().rate, Some(50.0));
    }

    #[test]
    fn capture_rate_needs_recent_evidence_from_this_generation() {
        let source = cameras(2);
        let (mut feed, handover) = channel(Duration::ZERO);
        let start = Instant::now();
        let fresh = || source.group(|_, _, _| 7).unwrap();
        let mut offer = |generation, images: ImageLease, ms| {
            handover.wish.store(WANTED, Ordering::Relaxed);
            feed.offer_for(generation, &images, start + Duration::from_millis(ms));
            handover.take(|| false).unwrap().capture_rate_hz
        };
        let first = Generation::INITIAL;
        let same = fresh();
        for ms in [0, 300, 600] {
            assert_eq!(offer(first, same.clone(), ms), None);
        }
        drop(same);
        assert_eq!(offer(first, fresh(), 750), None);
        assert_eq!(offer(first, fresh(), 1000), Some(2.0));
        assert_eq!(offer(first, fresh(), 900), None);
        assert_eq!(offer(first, fresh(), 2300), None);
        assert_eq!(offer(first, fresh(), 2600), None);
        assert_eq!(offer(first, fresh(), 2800), Some(4.0));
        let next = Generation(2);
        handover.switch_to(next);
        assert_eq!(offer(next, fresh(), 2900), None);
        assert_eq!(offer(next, fresh(), 3600), None);
        assert_eq!(offer(next, fresh(), 4300), Some(2.0 / 1.4));
    }

    #[test]
    fn capture_rate_follows_slow_groups_and_forgets_fast_ones_after_a_stall() {
        let source = cameras(1);
        let (mut feed, _handover) = channel(Duration::ZERO);
        let start = Instant::now();
        let mut sample = |ms| {
            let group = source.group(|_, _, _| 7).unwrap();
            feed.measure(
                Generation::INITIAL,
                &group,
                start + Duration::from_millis(ms),
            )
        };
        // A 2 Hz source with jitter can take more than a second for two intervals.
        assert_eq!(sample(0), None);
        assert_eq!(sample(510), None);
        assert_eq!(sample(1020), Some(2.0 / 1.02));
        assert_eq!(sample(1540), Some(2.0 / 1.02));
        assert_eq!(sample(2020), Some(2.0));
        // A stall ends the previous measurement. Jitter at 1 Hz still fits.
        assert_eq!(sample(4020), None);
        assert_eq!(sample(5100), None);
        assert_eq!(sample(6020), Some(1.0));
        for n in 1..50 {
            let _ = sample(6020 + n * 10);
        }
        assert_eq!(sample(6520), Some(100.0));
        assert_eq!(sample(6530), Some(100.0));
        assert_eq!(sample(6540), Some(100.0));
        assert_eq!(sample(7240), None);
        assert_eq!(sample(7940), Some(2.0 / 1.4));
        assert_eq!(sample(8640), Some(2.0 / 1.4));
    }

    #[test]
    fn old_offers_cannot_displace_new_ones_or_borrow_another_slot() {
        let cameras = cameras(2);
        let (mut feed, handover) = channel(Duration::ZERO);
        handover.wish.store(WANTED, Ordering::Relaxed);
        feed.offer(&cameras.group(|_, _, _| 7).unwrap());
        let next = Generation(2);
        handover.switch_to(next);
        let previous = handover.take(|| false).unwrap();
        assert_eq!(previous.generation, Generation::INITIAL);
        feed.offer_for(next, &cameras.group(|_, _, _| 8).unwrap(), Instant::now());
        assert_eq!(cameras.pool.usage().retained, 1);
        drop(previous);
        handover.wish.store(WANTED, Ordering::Relaxed);
        feed.offer(&cameras.group(|_, _, _| 7).unwrap());
        assert_eq!(cameras.pool.usage().retained, 0);
        feed.offer_for(next, &cameras.group(|_, _, _| 8).unwrap(), Instant::now());
        feed.offer(&cameras.group(|_, _, _| 7).unwrap());
        handover.want_nothing();
        feed.offer(&cameras.group(|_, _, _| 7).unwrap());
        assert_eq!(cameras.pool.usage().retained, 1);
        assert_eq!(handover.take(|| false).unwrap().generation, next);
        assert!(feed.withdraw());
        assert_eq!(cameras.pool.usage().retained, 0);
    }

    #[test]
    fn an_idle_poll_cannot_undo_a_confirmed_return() {
        let cameras = cameras(1);
        let (mut feed, handover) = channel(Duration::ZERO);
        handover.wish.store(WANTED, Ordering::Relaxed);
        feed.offer(&cameras.group(|_, _, _| 7).unwrap());
        let borrowed = handover.take(|| false).unwrap();
        assert!(!feed.withdraw());
        drop(borrowed);
        assert!(feed.withdraw());
        assert_eq!(cameras.pool.usage().retained, 0);

        // The worker still polls for offers while the next camera open waits.
        let exchange = handover.exchange.upgrade().unwrap();
        let _poll = lock(&exchange);
        assert!(feed.withdraw());
    }

    #[test]
    fn a_dropped_feed_leaves_no_images_with_the_preview() {
        let cameras = cameras(1);
        let retained = || cameras.pool.usage().retained;
        let offered = || {
            let (mut feed, handover) = channel(Duration::ZERO);
            handover.wish.store(WANTED, Ordering::Relaxed);
            feed.offer(&cameras.group(|_, _, _| 7).unwrap());
            assert_eq!(retained(), 1);
            (feed, handover)
        };
        // While the preview copies, after that, and before it.
        let (feed, handover) = offered();
        let borrowed = handover.take(|| false).unwrap();
        drop(feed);
        assert_eq!(retained(), 1, "the preview still reads them");
        drop(borrowed);
        assert_eq!(retained(), 0);

        let (feed, handover) = offered();
        drop(handover.take(|| false));
        assert_eq!(retained(), 1, "the recorder gives them back");
        drop(feed);
        assert_eq!(retained(), 0);

        let (feed, _handover) = offered();
        drop(feed);
        assert_eq!(retained(), 0);
    }

    #[test]
    fn an_offer_that_a_stopped_preview_ignored_comes_back() {
        let cameras = cameras(2);
        let (mut feed, handover) = channel(Duration::ZERO);
        handover.wish.store(WANTED, Ordering::Relaxed);
        feed.offer(&cameras.group(|_, _, _| 7).unwrap());
        assert!(handover.take(|| true).is_none());
        assert_eq!(cameras.pool.usage().retained, 1);
        feed.offer(&cameras.group(|_, _, _| 8).unwrap());
        assert_eq!(cameras.pool.usage().retained, 0);
    }

    /// Different numbers below a limit, the same ones in every run.
    fn random(mut seed: u64) -> impl FnMut(u64) -> u64 {
        move |limit| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) % limit
        }
    }

    fn spin(turns: u64) {
        for _ in 0..turns {
            std::hint::spin_loop();
        }
    }

    #[test]
    fn one_group_at_most_is_lent_whatever_both_ends_do() {
        const ROUNDS: u64 = 200;
        const STEPS: u64 = 250;
        let cameras = cameras(4);
        let retained = || cameras.pool.usage().retained;
        let taken = AtomicU64::new(0);
        for round in 0..ROUNDS {
            let (mut feed, handover) = channel(Duration::ZERO);
            let is_stopped = AtomicBool::new(false);
            let show_images = || {
                let mut random = random(2 * round);
                while !is_stopped.load(Ordering::Relaxed) {
                    // As in the image thread, a panic gives the images back.
                    let _ = catch_unwind(AssertUnwindSafe(|| {
                        let group = handover.take(|| is_stopped.load(Ordering::Relaxed));
                        taken.fetch_add(group.is_some().into(), Ordering::Relaxed);
                        spin(random(300));
                        if random(8) == 0 {
                            resume_unwind(Box::new("while borrowed"));
                        }
                    }));
                    if random(4) == 0 {
                        handover.want_nothing();
                        spin(random(300));
                    }
                }
            };
            let first_excess = thread::scope(|scope| {
                scope.spawn(show_images);
                let mut random = random(2 * round + 1);
                let first_excess = (0..STEPS).find(|_| {
                    // The second offer often meets the preview at the first one.
                    let groups = [7, 8].map(|sample| cameras.group(|_, _, _| sample));
                    for group in groups {
                        feed.offer(&group.expect("a free slot"));
                    }
                    spin(random(100));
                    let is_withdrawn = random(16) == 0 && feed.withdraw();
                    retained() > if is_withdrawn { 0 } else { 1 }
                });
                drop(feed);
                is_stopped.store(true, Ordering::Relaxed);
                first_excess
            });
            assert_eq!(first_excess, None, "round {round}");
            assert_eq!(retained(), 0, "round {round}");
        }
        let taken = taken.into_inner();
        assert!(taken > ROUNDS);
    }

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
