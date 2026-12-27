use std::{
    collections::BTreeMap,
    io,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{
    BoundaryReading, CameraError, CaptureFault, CompletedGroup, CounterReport, Deliveries,
    FailedImage, Frame, FromCameras, MonotonicNanos, PulseReading, QuietBoundaries, StartCapture,
};
use cam_recorder_images::CameraPool;
use cam_recorder_model::CameraName;

use crate::{
    Cameras, CapturedImage,
    copying::{Copied, Copying},
    first_pulses::FirstPulses,
    front_input,
    outputs::Output,
    session::Shared,
    spawn,
};

/// How often a thread that waits for the next group looks whether it should stop.
const CHECK_INTERVAL: Duration = Duration::from_millis(5);
const COUNTER_INTERVAL: Duration = Duration::from_secs(1);
/// How long a start waits at most until the first pulses are answered. At a rate
/// that needs longer, a camera that skips pulses is a fault instead.
const FIRST_PULSES_LIMIT: Duration = Duration::from_secs(1);
/// How long the threads of a capture have at least to end. They notice it within
/// some milliseconds, unless a call to the cameras takes longer.
const ENDING_TIME: Duration = Duration::from_secs(1);

/// The threads between a start and a stop of the acquisition.
///
/// Dropping it only asks the threads to end. [`Self::end`] waits for them.
#[derive(Debug)]
pub struct Capture<C: Cameras> {
    context: Arc<Context<C>>,
    threads: Vec<JoinHandle<()>>,
    /// Closing it ends the reading of the counters at once.
    counters: Option<Sender<()>>,
}

#[derive(Debug)]
struct Context<C: Cameras> {
    cameras: Arc<C>,
    shared: Arc<Shared>,
    pool: Arc<CameraPool>,
    /// Time between two readings of the counts.
    quiet: Duration,
    ending: AtomicBool,
    frame_rate_hz: f64,
    /// Whether all cameras have answered the first pulses one by one.
    confirmed: AtomicBool,
    phase: Mutex<Phase>,
    sent: Mutex<Sent>,
    /// Counts how often the capture thread began to wait with nothing in hand.
    waits: AtomicU64,
    /// Since when images have to come, while pulses do.
    pulses_since: Mutex<Option<Instant>>,
}

/// What the recorder has been told.
#[derive(Debug)]
struct Sent {
    images: BTreeMap<CameraName, Delivered>,
    /// The last counts were read, so nothing may follow that they do not contain.
    is_final: bool,
}

/// Images of one camera since the start.
#[derive(Clone, Copy, Debug, Default)]
struct Delivered {
    sent: u64,
    /// Taken from the driver, and neither in a group nor in a fault yet.
    in_hand: u64,
}

/// Who hears about an error of the capture thread.
#[derive(Debug)]
enum Phase {
    /// The request to start is not answered yet, so the error is its answer.
    Starting,
    Failed(CameraError),
    /// The error is a message of its own.
    Started,
    /// This message was sent.
    Reported,
}

impl<C: Cameras> Capture<C> {
    /// Acquisition has started, and the pulses are stopped.
    pub fn start(
        cameras: &Arc<C>,
        shared: &Arc<Shared>,
        pool: Arc<CameraPool>,
        frame_rate_hz: f64,
        request: StartCapture,
    ) -> io::Result<Self> {
        let shapes = pool.layout().shapes();
        let images = shapes.map(|(camera, _)| (camera, Delivered::default()));
        let context = Arc::new(Context {
            cameras: Arc::clone(cameras),
            phase: Mutex::new(Phase::Starting),
            shared: Arc::clone(shared),
            sent: Mutex::new(Sent {
                images: images.collect(),
                is_final: false,
            }),
            pool,
            quiet: request.quiet,
            ending: AtomicBool::new(false),
            frame_rate_hz,
            confirmed: AtomicBool::new(false),
            waits: AtomicU64::new(0),
            pulses_since: Mutex::new(None),
        });
        let mut capture = Self {
            context,
            threads: Vec::new(),
            counters: None,
        };
        match capture.spawn_all(request) {
            Ok(()) => Ok(capture),
            Err(error) => {
                capture.end();
                Err(error)
            }
        }
    }

    fn spawn_all(&mut self, request: StartCapture) -> io::Result<()> {
        self.spawn("capture", move |context| {
            context.deliver_groups(request.group_limit);
        })?;
        self.context.report_counters();
        let (counters, closed) = channel();
        self.counters = Some(counters);
        self.spawn("read counters", move |context| {
            context.watch_counters(&closed);
        })?;
        self.spawn("read pulses", move |context| {
            context.watch_pulses(request.pulse_reading_interval);
        })?;
        if request.watch_front_input {
            self.spawn("read front input", |context| {
                let stopped = || context.ending() || context.has_failed();
                front_input::watch(&*context.cameras, stopped, &context.shared.out);
            })?;
        }
        Ok(())
    }

    fn spawn(
        &mut self,
        name: &str,
        work: impl FnOnce(&Context<C>) + Send + 'static,
    ) -> io::Result<()> {
        let context = Arc::clone(&self.context);
        self.threads.push(spawn(name, move || work(&context))?);
        Ok(())
    }

    /// Reads the counts until two readings agree, and at most until `limit` has
    /// passed or the process has to end. The pulses must be stopped.
    pub fn boundaries(&self, limit: Duration) -> QuietBoundaries {
        let give_up = Instant::now() + limit;
        let capture_ended = || self.threads.first().is_none_or(JoinHandle::is_finished);
        let mut earlier = self.context.read_counts(false);
        loop {
            // An image that was just taken is in no count for a moment. If the
            // capture thread begins to wait between the readings, it was not
            // stuck in this moment during both.
            let waits = self.context.waits.load(SeqCst);
            if !self.context.sleep(self.context.quiet) {
                return QuietBoundaries {
                    earlier: None,
                    later: earlier,
                    is_complete: false,
                };
            }
            let counted = self.context.waits.load(SeqCst) != waits || capture_ended();
            let boundaries = QuietBoundaries {
                earlier: Some(earlier),
                later: self.context.read_counts(false),
                is_complete: counted,
            };
            if boundaries.settled() || Instant::now() >= give_up {
                return boundaries;
            }
            earlier = boundaries.later;
        }
    }

    /// Reads the counts for the last time, once no more images come or `limit` has
    /// passed. The pulses must be stopped.
    ///
    /// All threads end before the last reading, so that every image is in it. If one
    /// does not end in time, the reading is not complete and no group is sent any
    /// more. Returns whether all have ended.
    pub fn finish(&mut self, limit: Duration) -> (QuietBoundaries, bool) {
        let give_up = Instant::now() + limit;
        let quiet = self.boundaries(limit);
        let has_ended = self.end_until(give_up.max(Instant::now() + ENDING_TIME));
        let boundaries = QuietBoundaries {
            earlier: quiet.earlier,
            later: self.context.read_counts(true),
            is_complete: has_ended,
        };
        (boundaries, has_ended)
    }

    /// Asks all threads to end, and returns whether they have ended until then.
    fn end_until(&mut self, give_up: Instant) -> bool {
        self.ask_to_end();
        while !self.threads.iter().all(JoinHandle::is_finished) {
            if Instant::now() >= give_up {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
        true
    }

    fn ask_to_end(&mut self) {
        self.context.ending.store(true, SeqCst);
        self.counters = None;
    }

    /// Says whether pulses come now. While they do, they are counted, and silence of all
    /// cameras is a fault. Call this after they have started and before they stop.
    pub fn expect_images(&self, expected: bool) {
        *self.context.pulses_since() = expected.then(Instant::now);
    }

    /// Fails if the capture has failed.
    pub fn check(&self) -> Result<(), CameraError> {
        match &*self.context.phase() {
            Phase::Failed(error) => Err(error.clone()),
            Phase::Starting | Phase::Started | Phase::Reported => Ok(()),
        }
    }

    /// Waits until the first pulses are answered, which are running now. An error of
    /// the capture until then is the answer to the request to start.
    pub fn await_first_pulses(&self) -> Result<(), CameraError> {
        // Three images take five periods if only every second pulse is answered.
        let limit = Duration::try_from_secs_f64(8.0 / self.context.frame_rate_hz);
        let limit = limit.map_or(FIRST_PULSES_LIMIT, |limit| {
            (limit + Duration::from_millis(100)).min(FIRST_PULSES_LIMIT)
        });
        let give_up = Instant::now() + limit;
        while !self.context.confirmed.load(SeqCst) && Instant::now() < give_up {
            self.check()?;
            if !self.context.sleep(Duration::from_millis(1)) {
                let text = "the camera process is ending";
                return Err(CameraError::NotPossibleNow(text.to_owned()));
            }
        }
        Ok(())
    }

    /// Answers the request to start, unless the capture has failed until now. A
    /// later failure is reported after this answer.
    pub fn announce(&self, boundaries: QuietBoundaries) -> Result<(), CameraError> {
        let mut phase = self.context.phase();
        if let Phase::Failed(error) = &*phase {
            return Err(error.clone());
        }
        *phase = Phase::Started;
        self.context.send(FromCameras::Started(Ok(boundaries)));
        Ok(())
    }

    /// Ends all threads. Afterwards no image is held.
    pub fn end(mut self) {
        self.ask_to_end();
        for thread in self.threads.drain(..) {
            // A panic has raised the alarm already.
            let _ = thread.join();
        }
    }
}

impl<C: Cameras> Drop for Capture<C> {
    fn drop(&mut self) {
        self.context.ending.store(true, SeqCst);
    }
}

impl<C: Cameras> Context<C> {
    fn ending(&self) -> bool {
        self.ending.load(SeqCst) || self.shared.alarm.raised().is_some()
    }

    /// Returns false as soon as the process has to end.
    fn sleep(&self, time: Duration) -> bool {
        let until = Instant::now() + time;
        while self.shared.alarm.raised().is_none() {
            let rest = until.saturating_duration_since(Instant::now());
            if rest.is_zero() {
                return true;
            }
            thread::sleep(rest.min(CHECK_INTERVAL));
        }
        false
    }

    fn phase(&self) -> MutexGuard<'_, Phase> {
        // Every change is complete before anything can panic.
        self.phase.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn has_failed(&self) -> bool {
        matches!(*self.phase(), Phase::Failed(_) | Phase::Reported)
    }

    fn pulses_since(&self) -> MutexGuard<'_, Option<Instant>> {
        // It only ever changes as a whole.
        self.pulses_since
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Sends a message of this capture, unless its last counts were read.
    fn send(&self, message: FromCameras) {
        let sent = self.sent();
        if !sent.is_final {
            self.shared.out.send(message);
        }
    }

    fn sent(&self) -> MutexGuard<'_, Sent> {
        // Every change is complete before anything can panic.
        self.sent.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// After the last reading nothing of this capture is sent any more.
    fn read_counts(&self, is_last: bool) -> BoundaryReading {
        // Images only move from the driver to this process, so reading in this
        // order can count one twice but cannot leave one out.
        let cameras = self.pool.layout().shapes();
        let waiting = cameras.map(|(camera, _)| (camera, self.cameras.waiting_images(camera)));
        let waiting: Vec<_> = waiting.collect();
        let delivered = {
            let mut sent = self.sent();
            sent.is_final |= is_last;
            sent.images.clone()
        };
        let cameras = waiting.into_iter().map(|(camera, waiting)| {
            let Delivered { sent, in_hand } = delivered[&camera];
            let deliveries = Deliveries {
                received: sent,
                queued: waiting.map(|waiting| waiting + in_hand),
            };
            (camera, deliveries)
        });
        BoundaryReading {
            cameras: cameras.collect(),
            pulse_count: self.cameras.pulse_count(),
        }
    }

    fn deliver_groups(&self, group_limit: Duration) {
        let cameras = self.pool.layout().shapes().map(|(camera, _)| camera);
        let mut first = FirstPulses::new(cameras, self.frame_rate_hz);
        let copying = Copying::new(self.pool.layout());
        let result: Result<(), Box<CaptureFault>> = thread::scope(|scope| {
            let helpers = copying.start_helpers(scope);
            let _helpers = helpers.map_err(|error| boxed(CameraError::failed(error)))?;
            while self.deliver_group(group_limit, &copying, &mut first)? {}
            Ok(())
        });
        if let Err(fault) = result
            && self.report(*fault)
        {
            // Nobody takes the images any more. If this fails, the alarm is raised.
            let _ = self.shared.outputs.turn_off(Output::Pulses);
        }
    }

    /// Returns false if the start reports it, which also stops the pulses.
    fn report(&self, fault: CaptureFault) -> bool {
        let mut phase = self.phase();
        if matches!(*phase, Phase::Starting) {
            *phase = Phase::Failed(fault.error().clone());
            return false;
        }
        // The last counts have an image of the fault only if the fault is not sent, so
        // no reading may come in between.
        let mut sent = self.sent();
        if !sent.is_final {
            for (camera, _) in fault.images() {
                sent.images.entry(camera).or_default().in_hand = 0;
            }
            self.shared.out.send(FromCameras::Fault(fault));
        }
        *phase = Phase::Reported;
        true
    }

    /// Sends the next group. Returns false if the capture ended before that. After
    /// an error nothing says any more which images belong together.
    fn deliver_group<'a>(
        &'a self,
        limit: Duration,
        copying: &Copying<'a, C::Image<'a>>,
        first: &mut FirstPulses,
    ) -> Result<bool, Box<CaptureFault>> {
        // All cameras come before the first copy. A copy in between would delay
        // the later cameras and make their driver buffers run out.
        let Received {
            images,
            mut frames,
            mut failures,
            has_ended,
        } = self.receive_group(limit).map_err(boxed)?;
        if has_ended || images.is_empty() {
            return failures.into_result().map(|()| !has_ended);
        }
        for (&camera, frame) in &frames {
            if let Frame::Delivered(facts) = frame
                && let Err(error) = first.add(camera, facts)
            {
                failures.add(error);
                return failures.into_result().map(|()| false);
            }
        }
        if first.are_confirmed() {
            self.confirmed.store(true, SeqCst);
        }

        // Until a slot is free the images stay in the buffers of the driver, so a
        // short delay of the recorder loses nothing. A failure must not wait for
        // long, and without a slot its images stay in the count of the queued ones.
        let give_up = failures.any().then(|| Instant::now() + limit);
        let slot = self.shared.slots.begin(&self.pool, || {
            self.ending() || give_up.is_some_and(|give_up| Instant::now() >= give_up)
        });
        let slot = match slot {
            Ok(Some(slot)) => slot,
            Ok(None) => return failures.into_result().map(|()| false),
            Err(error) => {
                failures.add(CameraError::failed(error));
                return failures.into_result().map(|()| false);
            }
        };
        let Copied {
            slot,
            images,
            failed,
        } = copying.copy(slot, images);
        for (camera, image) in failed {
            failures.images.insert(camera, image.clone());
            frames.insert(camera, Frame::Failed(image));
        }
        for (_, image) in images {
            if let Err(error) = image.release() {
                failures.add(error);
            }
        }
        let delivered: Vec<_> = frames
            .iter()
            .filter(|(_, frame)| matches!(frame, Frame::Delivered(_)))
            .map(|(&camera, _)| camera)
            .collect();
        let mut sent = self.sent();
        if sent.is_final {
            // The images stay in hand, which is what the last counts say. The slot
            // was not finished, so the next capture can fill it.
            return failures.into_result().map(|()| false);
        }
        self.shared.out.send(FromCameras::Group(CompletedGroup {
            slot: slot.finish(),
            frames,
            finished: MonotonicNanos::now(),
        }));
        for (camera, images) in &mut sent.images {
            images.in_hand = 0;
            images.sent += u64::from(delivered.contains(camera));
        }
        drop(sent);
        failures.into_result().map(|()| true)
    }

    /// Takes one image of each camera, unless the capture ends before.
    fn receive_group(&self, limit: Duration) -> Result<Received<C::Image<'_>>, CameraError> {
        let mut group = Received {
            images: BTreeMap::new(),
            frames: BTreeMap::new(),
            failures: Failures::default(),
            has_ended: false,
        };
        let began = Instant::now();
        let mut deadline = None;
        for (camera, _) in self.pool.layout().shapes() {
            let image = loop {
                if self.ending() {
                    group.has_ended = true;
                    return Ok(group);
                }
                if group.frames.is_empty() {
                    self.waits.fetch_add(1, SeqCst);
                }
                let now = Instant::now();
                let wait_until = deadline.map_or(now + CHECK_INTERVAL, |deadline: Instant| {
                    deadline.min(now + CHECK_INTERVAL)
                });
                let image = self.cameras.wait_image(camera, wait_until);
                if !matches!(image, Ok(None)) || deadline.is_some_and(|deadline| now >= deadline) {
                    break image;
                }
                if deadline.is_some() {
                    continue;
                }
                // Another camera may be the first one of the group.
                if self.other_image_waits(camera)? {
                    deadline = Some(Instant::now() + limit);
                } else if let Some(since) = *self.pulses_since()
                    && now.saturating_duration_since(since.max(began)) >= limit
                {
                    let limit = limit.as_secs_f64() * 1e3;
                    let error = format!("no camera delivered an image within {limit:.0} ms");
                    return Err(CameraError::failed(error));
                }
            };
            deadline = deadline.or_else(|| Some(Instant::now() + limit));
            let frame = match image {
                Ok(Some(image)) => {
                    let facts = image.facts().received_now();
                    self.take_in_hand(camera);
                    group.images.insert(camera, image);
                    Frame::Delivered(facts)
                }
                Ok(None) => {
                    let limit = limit.as_secs_f64() * 1e3;
                    let error = CameraError::failed(format_args!(
                        "{camera} delivered no image within {limit:.0} ms after the others"
                    ));
                    group.failures.add(error);
                    Frame::Missing
                }
                Err(image) => {
                    self.take_in_hand(camera);
                    group.failures.images.insert(camera, image.clone());
                    Frame::Failed(image)
                }
            };
            group.frames.insert(camera, frame);
        }
        Ok(group)
    }

    fn take_in_hand(&self, camera: CameraName) {
        self.sent().images.entry(camera).or_default().in_hand = 1;
    }

    fn other_image_waits(&self, camera: CameraName) -> Result<bool, CameraError> {
        for (other, _) in self.pool.layout().shapes() {
            if other != camera && self.cameras.waiting_images(other)? > 0 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Has a thread of its own, so that no image waits for a reading and no reading for
    /// an image.
    fn watch_pulses(&self, interval: Duration) {
        let mut due: Option<Instant> = None;
        while !self.ending() && !self.has_failed() {
            if self.pulses_since().is_none() {
                thread::sleep(CHECK_INTERVAL);
                continue;
            }
            let now = Instant::now();
            let rest = due.map_or(Duration::ZERO, |due| due.saturating_duration_since(now));
            if !rest.is_zero() {
                thread::sleep(rest.min(CHECK_INTERVAL));
                continue;
            }
            due = next_reading(due.unwrap_or(now), now, interval);
            if !self.shared.out.is_crowded() {
                let began = MonotonicNanos::now();
                let count = self.cameras.pulse_count();
                self.send(FromCameras::Pulses(PulseReading {
                    began,
                    ended: MonotonicNanos::now(),
                    count,
                }));
            }
            if due.is_none() {
                // The interval is longer than any recording.
                return;
            }
        }
    }

    fn watch_counters(&self, closed: &Receiver<()>) {
        let mut next = Instant::now();
        loop {
            next += COUNTER_INTERVAL;
            let rest = next.saturating_duration_since(Instant::now());
            let ended = closed.recv_timeout(rest) != Err(RecvTimeoutError::Timeout);
            self.report_counters();
            if ended {
                return;
            }
        }
    }

    fn report_counters(&self) {
        let at = MonotonicNanos::now();
        let cameras = self.pool.layout().shapes();
        let cameras = cameras.map(|(camera, _)| (camera, self.cameras.counters(camera)));
        let cameras = cameras.collect();
        self.send(FromCameras::Counters(CounterReport { at, cameras }));
    }
}

/// When to begin the reading after the one that was `due` and begins now, or `None` if that
/// is later than any recording.
///
/// Every wait takes a little too long. If that added up, the readings could stay at a few
/// parts of a period, which the interval is chosen to avoid.
fn next_reading(due: Instant, now: Instant, interval: Duration) -> Option<Instant> {
    let next = due.checked_add(interval)?;
    if next > now {
        Some(next)
    } else {
        now.checked_add(interval)
    }
}

struct Received<I> {
    images: BTreeMap<CameraName, I>,
    frames: BTreeMap<CameraName, Frame>,
    failures: Failures,
    /// The capture ended before every camera had its turn.
    has_ended: bool,
}

/// What went wrong with one group.
#[derive(Default)]
struct Failures {
    /// All of them are reported, because nothing else counts such an image.
    images: BTreeMap<CameraName, FailedImage>,
    /// The first one of any other kind.
    other: Option<CameraError>,
}

impl Failures {
    fn add(&mut self, error: CameraError) {
        self.other.get_or_insert(error);
    }

    fn any(&self) -> bool {
        self.other.is_some() || !self.images.is_empty()
    }

    fn into_result(mut self) -> Result<(), Box<CaptureFault>> {
        if let Some((camera, image)) = self.images.pop_first() {
            return Err(Box::new(CaptureFault::Image {
                camera,
                image,
                others: self.images,
            }));
        }
        self.other.map_or(Ok(()), |error| Err(boxed(error)))
    }
}

fn boxed(error: CameraError) -> Box<CaptureFault> {
    Box::new(error.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: Duration = Duration::from_micros(3090);

    #[test]
    fn readings_that_are_a_little_late_keep_their_average_interval() {
        let begin = Instant::now();
        let late = Duration::from_micros(100);
        let last = (0..1000).fold(begin, |due, _| {
            next_reading(due, due + late, INTERVAL).unwrap()
        });
        assert_eq!(last - begin, 1000 * INTERVAL);
    }

    #[test]
    fn missed_readings_are_not_made_up_for() {
        let due = Instant::now();
        let now = due + 7 * INTERVAL / 2;
        assert_eq!(next_reading(due, now, INTERVAL), Some(now + INTERVAL));
        assert_eq!(next_reading(due, now, Duration::MAX), None);
    }
}
