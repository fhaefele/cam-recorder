use std::{
    collections::BTreeMap,
    io,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{
    BoundaryReading, CameraError, CaptureFault, CaptureStart, CompletedGroup, CounterReport,
    Deliveries, FailedImage, Frame, FromCameras, MonotonicNanos, PulseReading, QuietBoundaries,
    StartCapture,
};
use cam_recorder_images::CameraPool;
use cam_recorder_model::CameraName;

use crate::{
    Cameras, CapturedImage,
    copying::{Copied, Copying},
    front_input,
    outputs::Output,
    session::Shared,
    spawn,
};

/// How often a thread that waits for the next group looks whether it should stop.
const CHECK_INTERVAL: Duration = Duration::from_millis(5);
/// The counter wraps after 65,536 pulses. The rest is for the time between the first pulse and
/// the note of it.
const PULSES_WITHOUT_WRAP: f64 = 65_000.0;
const COUNTER_INTERVAL: Duration = Duration::from_secs(1);
/// Why the pulses do not start if the cameras are too slow to tell that no image comes.
const IMAGES_UNKNOWN: &str = "it is not known whether images still arrive before the pulses, \
     because a call to the cameras did not return in time";
/// How long a start waits at most for the first images.
const FIRST_IMAGES_LIMIT: Duration = Duration::from_secs(1);
/// How long the threads of a capture have at least to end. They notice it within
/// some milliseconds, unless a call to the cameras takes longer.
const ENDING_TIME: Duration = Duration::from_secs(1);

/// The threads between a start and a stop of the acquisition.
///
/// Everything that they report goes through [`Context::send`]. It is silent once the last
/// counts were read, so a call that returns later cannot disturb the next capture.
///
/// Dropping it only asks the threads to end. [`Self::end`] waits for them.
#[derive(Debug)]
pub struct Capture<C: Cameras> {
    context: Arc<Context<C>>,
    /// The only thread that has images and writes to the pool. Acquisition cannot stop
    /// before it has ended.
    delivery: Option<JoinHandle<()>>,
    /// Those that only read, and have something to say at the end. No stop fails because
    /// of them.
    observers: Vec<JoinHandle<()>>,
    /// Closing it ends the reading of the counters at once.
    counters: Option<Sender<()>>,
    /// Present once the last counts were read with all images in them.
    last: Option<LastCounts>,
}

/// They stay right when stopping the acquisition fails.
#[derive(Clone, Debug)]
pub struct LastCounts {
    pub boundaries: QuietBoundaries,
    /// Images that the driver discarded.
    pub lost: BTreeMap<CameraName, Result<u64, CameraError>>,
    /// See [`CaptureEnd::has_last_counters`](cam_recorder_camera_protocol::CaptureEnd::has_last_counters).
    pub has_last_counters: bool,
    /// Whether no thread can have an image any more.
    pub has_ended: bool,
}

/// The newest [`ToCameras::FindBoundary`](cam_recorder_camera_protocol::ToCameras::FindBoundary)
/// that nobody has looked at.
#[derive(Debug, Default)]
pub struct BoundaryRequest(Mutex<Option<(u64, u64)>>);

impl BoundaryRequest {
    pub fn ask(&self, capture: u64, request: u64) {
        *self.lock() = Some((capture, request));
    }

    fn take(&self, capture: u64) -> Option<u64> {
        self.lock()
            .take_if(|(id, _)| *id == capture)
            .map(|(_, request)| request)
    }

    fn lock(&self) -> MutexGuard<'_, Option<(u64, u64)>> {
        // It only ever changes as a whole.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A request that waits until these groups were sent.
#[derive(Debug)]
struct Boundary {
    request: u64,
    /// Complete in the driver at the last check, and not sent yet.
    groups: u64,
}

#[derive(Debug)]
struct Context<C: Cameras> {
    id: u64,
    cameras: Arc<C>,
    shared: Arc<Shared>,
    names: Vec<CameraName>,
    /// Time between two readings of the counts.
    quiet: Duration,
    ending: AtomicBool,
    /// Whether every camera has delivered its first image.
    has_first_images: AtomicBool,
    phase: Mutex<Phase>,
    sent: Mutex<Sent>,
    /// How many calls that wait for an image have returned. What they brought is counted
    /// already then.
    calls: AtomicU64,
    /// Once per start, leave the queues alone for the final look before pulses.
    pause_reader: AtomicBool,
    reader_paused: AtomicBool,
    /// Since when images have to come, while pulses do.
    pulses_since: Mutex<Option<Instant>>,
    frame_rate_hz: f64,
    /// When the pulses of this capture began, and their count before the first one.
    count_before: OnceLock<(Instant, u64)>,
}

/// What the recorder has been told.
#[derive(Debug)]
struct Sent {
    images: BTreeMap<CameraName, Delivered>,
    /// An image without a number was counted, which may have been none.
    is_uncertain: bool,
    /// When the most recent report before the final one finished.
    counters_reported: Option<Instant>,
    /// The counters of the board were read once more after the pulses, and reported.
    has_last_counters: bool,
    /// The last counts were read, so nothing may follow that they do not contain.
    is_final: bool,
}

/// Images of one camera since the start.
#[derive(Clone, Copy, Debug, Default)]
struct Delivered {
    /// In a group, or in a fault because they cannot be used.
    reported: u64,
    /// Taken from the driver, and not reported yet.
    in_hand: u64,
    /// When the last one was taken.
    received: Option<MonotonicNanos>,
}

impl Delivered {
    /// Returns when the image was taken, which is later than for the one before. Two
    /// readings of the clock can be equal.
    fn take_in_hand(&mut self, now: MonotonicNanos) -> MonotonicNanos {
        let next = self.received.map(|last| MonotonicNanos(last.0 + 1));
        let received = next.map_or(now, |next| next.max(now));
        self.received = Some(received);
        self.in_hand = 1;
        received
    }
}

/// All images of the capture at one moment.
#[derive(Debug)]
struct Images {
    /// Before the first camera was asked. An image that came later can be missing here.
    began: Instant,
    /// In the driver.
    waiting: BTreeMap<CameraName, Result<u64, CameraError>>,
    taken: BTreeMap<CameraName, Delivered>,
    /// See [`Sent::is_uncertain`].
    is_uncertain: bool,
    /// Whether every image that the driver had given away is in `taken`.
    has_all: bool,
}

/// One reading of all counts.
#[derive(Debug)]
struct Counts {
    /// See [`Images::began`].
    began: Instant,
    reading: BoundaryReading,
    /// Whether each camera has made as many images as pulses came.
    all_answered: bool,
    /// See [`Sent::is_uncertain`].
    is_uncertain: bool,
    /// See [`Images::has_all`].
    has_all: bool,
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
    pub fn id(&self) -> u64 {
        self.context.id
    }

    /// Acquisition has started, and the pulses are stopped.
    pub fn start(
        cameras: &Arc<C>,
        shared: &Arc<Shared>,
        pool: Arc<CameraPool>,
        frame_rate_hz: f64,
        id: u64,
        request: StartCapture,
    ) -> io::Result<Self> {
        let names: Vec<_> = pool.layout().shapes().map(|(camera, _)| camera).collect();
        let images = names.iter().map(|&camera| (camera, Delivered::default()));
        let context = Arc::new(Context {
            id,
            cameras: Arc::clone(cameras),
            phase: Mutex::new(Phase::Starting),
            shared: Arc::clone(shared),
            sent: Mutex::new(Sent {
                images: images.collect(),
                is_uncertain: false,
                counters_reported: None,
                has_last_counters: false,
                is_final: false,
            }),
            names,
            quiet: request.quiet,
            ending: AtomicBool::new(false),
            has_first_images: AtomicBool::new(false),
            calls: AtomicU64::new(0),
            pause_reader: AtomicBool::new(false),
            reader_paused: AtomicBool::new(false),
            pulses_since: Mutex::new(None),
            frame_rate_hz,
            count_before: OnceLock::new(),
        });
        let mut capture = Self {
            context,
            delivery: None,
            observers: Vec::new(),
            counters: None,
            last: None,
        };
        match capture.spawn_all(pool, request) {
            Ok(()) => Ok(capture),
            Err(error) => {
                capture.end();
                Err(error)
            }
        }
    }

    fn spawn_all(&mut self, pool: Arc<CameraPool>, request: StartCapture) -> io::Result<()> {
        self.delivery = Some(self.spawn("capture", move |context| {
            context.deliver_groups(&pool, request.group_limit);
        })?);
        self.context.report_counters(false);
        let (counters, closed) = channel();
        self.counters = Some(counters);
        let observer = self.spawn("read counters", move |context| {
            context.watch_counters(&closed);
        })?;
        self.observers.push(observer);
        if request.watch_front_input {
            let observer = self.spawn("read front input", |context| {
                let stopped = || context.ending() || context.has_failed();
                front_input::watch(&*context.cameras, context.id, stopped, |message| {
                    context.send(message)
                });
            })?;
            self.observers.push(observer);
        }
        // Nobody waits for its end. A reading that is still under way then has nothing to
        // say any more.
        self.spawn("read pulses", move |context| {
            context.watch_pulses(request.pulse_reading_interval);
        })?;
        Ok(())
    }

    fn spawn(
        &self,
        name: &str,
        work: impl FnOnce(&Context<C>) + Send + 'static,
    ) -> io::Result<JoinHandle<()>> {
        let context = Arc::clone(&self.context);
        spawn(name, move || work(&context))
    }

    /// Reads the counts until two readings agree and no image can be on its way, and at
    /// most until `limit` has passed or the process has to end. The pulses must be stopped.
    fn boundaries(&self, limit: Duration, stopping_with_pulses_off: bool) -> QuietBoundaries {
        let stopped = Instant::now();
        let give_up = stopped + limit;
        let mut earlier = self.read_counts();
        loop {
            if !self.context.sleep(self.context.quiet) {
                return QuietBoundaries {
                    earlier: None,
                    later: earlier.reading,
                    is_complete: false,
                    is_none_on_its_way: false,
                };
            }
            let reader_ended = stopping_with_pulses_off && self.has_delivered();
            let later = self.read_counts();
            let boundaries = QuietBoundaries {
                earlier: Some(earlier.reading),
                is_none_on_its_way: later.is_none_on_its_way(stopped),
                later: later.reading.clone(),
                is_complete: later.has_all && !later.is_uncertain,
            };
            // After a delivery fault an extra pulse can leave images queued
            // with no reader to take them. Once a complete reading matches
            // the previous counts, waiting cannot empty that queue. Return
            // it as unsettled.
            let stable_after_exit = reader_ended
                && boundaries.is_complete
                && boundaries.earlier.as_ref() == Some(&boundaries.later)
                && boundaries.failure().is_none();
            // Uncertain counts never settle, however long this waits.
            let is_over =
                (later.is_uncertain || stable_after_exit) && boundaries.is_none_on_its_way;
            if boundaries.settled() || is_over || Instant::now() >= give_up {
                return boundaries;
            }
            earlier = later;
        }
    }

    fn read_counts(&self) -> Counts {
        self.context.read_counts(false, || {
            self.call_returned_by(Instant::now() + self.context.quiet)
        })
    }

    /// Only an image call that returned late and empty permits a fresh start. The
    /// caller still has to stop acquisition before it can report that to the recorder.
    pub fn baseline(&mut self, limit: Duration) -> Result<QuietBoundaries, CameraError> {
        let boundaries = self.boundaries(limit.max(2 * self.context.quiet), false);
        self.check()?;
        let unexpected =
            || CameraError::failed("images or pulses arrive although the generator is stopped");
        if boundaries.settled() {
            if self.has_activity(&boundaries.later, limit)? {
                return Err(unexpected());
            }
            return Ok(boundaries);
        }
        if let Some(error) = boundaries.failure() {
            return Err(error.clone());
        }
        let Some(earlier) = &boundaries.earlier else {
            return Err(CameraError::failed(IMAGES_UNKNOWN));
        };
        let has_image = |camera: &Deliveries| camera.received > 0 || camera.queued != Ok(0);
        if boundaries.is_complete
            || !boundaries.is_none_on_its_way
            || earlier != &boundaries.later
            || earlier.cameras.values().any(has_image)
        {
            return Err(unexpected());
        }
        // The outstanding call could still hold an image or fail. Join it and
        // check the driver again while the acquisition is still open.
        self.context
            .shared
            .outputs
            .turn_off(Output::Pulses)
            .map_err(|failure| failure.error)?;
        self.end_delivery();
        if self.has_activity(earlier, Duration::ZERO)? {
            return Err(unexpected());
        }
        for &camera in &self.context.names {
            if self.context.cameras.lost_images(camera)? != 0 {
                return Err(unexpected());
            }
        }
        Err(CameraError::UnsettledBaseline)
    }

    /// Whether an image or pulse has come since the quiet readings.
    ///
    /// A call that has not returned yet may have one. That proves nothing on a busy computer,
    /// so this asks again until it is known, and fails only after `limit`.
    fn has_activity(&self, before: &BoundaryReading, limit: Duration) -> Result<bool, CameraError> {
        let give_up = Instant::now() + limit;
        let returned = || self.call_returned_by(give_up.min(Instant::now() + self.context.quiet));
        loop {
            self.check()?;
            let images = self.context.read_images(false, returned);
            let mut has_come = false;
            // The late call can be for one camera while the image is from another. It can have
            // come after the driver was asked, so this asks once more.
            let names = self.context.names.iter();
            let now = names.map(|&camera| self.context.cameras.waiting_images(camera));
            for waiting in images.waiting.into_values().chain(now) {
                has_come |= waiting? > 0;
            }
            if has_come || self.context.has_taken_image() {
                return Ok(true);
            }
            if self.delivery.is_none() {
                // Already joined after an unsettled baseline.
                return Ok(before.pulse_count != Ok(self.context.cameras.pulse_count()?));
            }
            if images.has_all {
                break;
            }
            if self.context.ending() || Instant::now() >= give_up {
                return Err(CameraError::failed(IMAGES_UNKNOWN));
            }
        }

        // A new call could have taken an image during the second round.
        // Another camera's queue can fill while that call returns. Check both
        // with the reader paused between calls, then let it run before the
        // generator starts (the call that starts it can itself be slow).
        self.context.pause_reader.store(true, SeqCst);
        let result = self.check_paused_reader(before, give_up);
        self.context.pause_reader.store(false, SeqCst);
        result
    }

    fn check_paused_reader(
        &self,
        before: &BoundaryReading,
        give_up: Instant,
    ) -> Result<bool, CameraError> {
        let check_time = || {
            self.context.shared.check_start()?;
            if Instant::now() >= give_up {
                return Err(CameraError::failed(IMAGES_UNKNOWN));
            }
            Ok(())
        };
        while !self.context.reader_paused.load(SeqCst) && !self.has_delivered() {
            if self.context.has_taken_image() {
                return Ok(true);
            }
            check_time()?;
            thread::sleep(Duration::from_millis(1));
        }
        // An empty queue does not rule out a reader that failed and exited.
        self.check()?;
        if self.context.has_taken_image() {
            return Ok(true);
        }
        // A pulse may still have an image in flight. Count it before reading
        // the queues, which can fill during that call. Repeat both checks if
        // the whole survey took longer than a normal polling interval.
        loop {
            check_time()?;
            let began = Instant::now();
            if before.pulse_count != Ok(self.context.cameras.pulse_count()?) {
                return Ok(true);
            }
            for &camera in &self.context.names {
                check_time()?;
                if self.context.cameras.waiting_images(camera)? > 0 {
                    return Ok(true);
                }
            }
            check_time()?;
            if began.elapsed() <= CHECK_INTERVAL {
                return Ok(false);
            }
        }
    }

    /// Waits until the call that was looking for an image has returned, but not for long.
    ///
    /// Until then it can have an image that is neither in the driver nor in a count.
    fn call_returned_by(&self, deadline: Instant) -> bool {
        let calls = self.context.calls.load(SeqCst);
        wait_until(deadline, || {
            self.context.calls.load(SeqCst) != calls || self.has_delivered()
        })
    }

    /// Reads the counts for the last time, once no more images come or `limit` has
    /// passed. The pulses must be stopped.
    ///
    /// The thread with the images ends before the last reading, so that every image is in
    /// it. If it does not end in time, the reading is not complete and no group is sent any
    /// more. This can be called again then. Otherwise the same counts are returned again.
    pub fn finish(&mut self, limit: Duration, pulses_off: bool) -> LastCounts {
        if let Some(last) = &self.last {
            return last.clone();
        }
        let stopped = Instant::now();
        let give_up = stopped + limit;
        let quiet = self.boundaries(limit, pulses_off);
        self.ask_to_end();
        let least = Instant::now() + ENDING_TIME;
        let has_ended = wait_until(give_up.max(least), || self.has_delivered());
        // Without their last reading of the counters nobody can prove the last images.
        self.wait_for_observers(give_up.max(least));
        // A periodic reading can still have been in progress at the stop. Give the
        // final reading that time back, within the extra second for ending the threads.
        let reported = self.context.sent().counters_reported;
        if let Some(at) = reported.filter(|&at| at > stopped) {
            let overlap = (at - stopped).min(ENDING_TIME);
            wait_until(give_up + overlap, || self.context.sent().has_last_counters);
        }
        let later = self.context.read_counts(true, || has_ended);
        let lost = self.context.names.iter();
        let last = LastCounts {
            boundaries: later.final_boundaries(stopped, quiet),
            // Last, because the driver can still lose an image of the last pulses.
            lost: lost
                .map(|&camera| (camera, self.context.cameras.lost_images(camera)))
                .collect(),
            has_last_counters: self.context.sent().has_last_counters,
            has_ended,
        };
        if has_ended {
            self.last = Some(last.clone());
        }
        last
    }

    /// Whether the thread with the images has ended.
    fn has_delivered(&self) -> bool {
        self.delivery.as_ref().is_none_or(JoinHandle::is_finished)
    }

    fn wait_for_observers(&self, give_up: Instant) {
        wait_until(give_up, || {
            self.observers.iter().all(JoinHandle::is_finished)
        });
    }

    fn ask_to_end(&mut self) {
        self.context.ending.store(true, SeqCst);
        self.counters = None;
    }

    /// The pulses have started, so from now on they are counted, and silence of all cameras
    /// is a fault. `before` has the counts from before the first pulse.
    pub fn expect_images(&self, before: &QuietBoundaries) {
        if let Ok(count) = before.later.pulse_count {
            // Only the first start of a capture counts.
            let _ = self.context.count_before.set((Instant::now(), count));
        }
        *self.context.pulses_since() = Some(Instant::now());
    }

    /// Call this before the pulses stop.
    pub fn expect_silence(&self) {
        *self.context.pulses_since() = None;
    }

    /// Fails if the capture has failed.
    fn check(&self) -> Result<(), CameraError> {
        match &*self.context.phase() {
            Phase::Failed(error) => Err(error.clone()),
            Phase::Starting | Phase::Started | Phase::Reported => Ok(()),
        }
    }

    /// Waits for the first image of every camera, but not for long, and returns whether they
    /// came. The pulses are running now. An error of the capture until then is the answer to
    /// the request to start.
    pub fn await_first_images(&self) -> Result<bool, CameraError> {
        // At low rates the images need some periods, at high ones the transfer needs its time.
        let limit = Duration::try_from_secs_f64(8.0 / self.context.frame_rate_hz);
        let limit = limit.map_or(FIRST_IMAGES_LIMIT, |limit| {
            (limit + Duration::from_millis(100)).min(FIRST_IMAGES_LIMIT)
        });
        let give_up = Instant::now() + limit;
        loop {
            self.check()?;
            let has_come = self.context.has_first_images.load(SeqCst);
            if has_come || Instant::now() >= give_up {
                return Ok(has_come);
            }
            if !self.context.sleep(Duration::from_millis(1)) {
                let text = "the camera process is ending";
                return Err(CameraError::NotPossibleNow(text.to_owned()));
            }
        }
    }

    /// Answers the request to start, unless the capture has failed until now. A
    /// later failure is reported after this answer.
    pub fn announce(&self, start: CaptureStart) -> Result<(), CameraError> {
        let mut phase = self.context.phase();
        if let Phase::Failed(error) = &*phase {
            return Err(error.clone());
        }
        *phase = Phase::Started;
        self.context
            .send(FromCameras::Started(self.id(), Ok(start)));
        Ok(())
    }

    /// Ends the capture. Afterwards no image is held, nothing writes to the pool, and
    /// nothing is reported.
    pub fn end(&mut self) {
        self.end_delivery();
        self.wait_for_observers(Instant::now() + ENDING_TIME);
        self.context.sent().is_final = true;
    }

    fn end_delivery(&mut self) {
        self.ask_to_end();
        if let Some(delivery) = self.delivery.take() {
            // A panic has raised the alarm already.
            let _ = delivery.join();
        }
    }
}

/// Returns whether it became true in time.
fn wait_until(give_up: Instant, is_true: impl Fn() -> bool) -> bool {
    while !is_true() {
        if Instant::now() >= give_up {
            return false;
        }
        thread::sleep(Duration::from_millis(1));
    }
    true
}

impl Counts {
    fn final_boundaries(self, stopped: Instant, quiet: QuietBoundaries) -> QuietBoundaries {
        // A settled reading can prove the end even if the counter could
        // have wrapped by now. A provisional one can count a single image
        // both waiting and delivered. Keep only proof the last counts repeat.
        let confirmed = quiet.settled() && quiet.later == self.reading;
        QuietBoundaries {
            earlier: quiet.earlier,
            is_none_on_its_way: confirmed || self.is_none_on_its_way(stopped),
            later: self.reading,
            is_complete: self.has_all && !self.is_uncertain,
        }
    }

    /// Whether no image can come any more after the pulses have `stopped`. Nothing shows an
    /// image that is being transferred, so a missing one has some time to come.
    fn is_none_on_its_way(&self, stopped: Instant) -> bool {
        let waited = self.began.saturating_duration_since(stopped);
        self.all_answered || waited >= QuietBoundaries::LATEST_IMAGE
    }
}

impl<C: Cameras> Drop for Capture<C> {
    fn drop(&mut self) {
        self.context.ending.store(true, SeqCst);
    }
}

impl<C: Cameras> Context<C> {
    fn has_taken_image(&self) -> bool {
        self.sent()
            .images
            .values()
            .any(|image| image.reported > 0 || image.in_hand > 0)
    }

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

    /// After the last reading nothing of this capture is sent any more. `has_all` is asked
    /// after the driver, see [`Images::has_all`].
    fn read_images(&self, is_last: bool, has_all: impl FnOnce() -> bool) -> Images {
        // Images only move from the driver to this process, so reading in this
        // order can count one twice but cannot leave one out.
        let began = Instant::now();
        let cameras = self.names.iter();
        let waiting = cameras.map(|&camera| (camera, self.cameras.waiting_images(camera)));
        let waiting = waiting.collect();
        let has_all = has_all();
        let mut sent = self.sent();
        sent.is_final |= is_last;
        Images {
            began,
            waiting,
            taken: sent.images.clone(),
            is_uncertain: sent.is_uncertain,
            has_all,
        }
    }

    /// See [`Self::read_images`].
    fn read_counts(&self, is_last: bool, has_all: impl FnOnce() -> bool) -> Counts {
        let Images {
            began,
            waiting,
            taken,
            is_uncertain,
            has_all,
        } = self.read_images(is_last, has_all);
        let pulse_count = self.cameras.pulse_count();
        let pulses = self.pulses_until(&pulse_count);
        // No image is expected at the baseline. Once pulses have started,
        // a missing reading cannot show that every pulse was answered.
        let counted = self.count_before.get().is_none() || pulses.is_some();
        let mut all_answered = counted && !is_uncertain && !self.can_have_wrapped();
        let cameras = waiting.into_iter().map(|(camera, waiting)| {
            let delivered = taken[&camera];
            let queued = waiting.map(|waiting| waiting + delivered.in_hand);
            if let Some(pulses) = pulses {
                let lost = self.cameras.lost_images(camera);
                let known = queued.as_ref().ok().zip(lost.ok());
                let made = known.map(|(queued, lost)| delivered.reported + queued + lost);
                all_answered &= made.map(|made| made as u16) == Some(pulses);
            }
            let deliveries = Deliveries {
                received: delivered.reported,
                queued,
            };
            (camera, deliveries)
        });
        let reading = BoundaryReading {
            cameras: cameras.collect(),
            pulse_count,
        };
        Counts {
            began,
            reading,
            all_answered,
            is_uncertain,
            has_all,
        }
    }

    /// The pulses of this capture until this reading of their counter.
    fn pulses_until(&self, count: &Result<u64, CameraError>) -> Option<u16> {
        let (_, before) = self.count_before.get()?;
        // The counter has at least 16 bits and wraps.
        Some(count.as_ref().ok()?.wrapping_sub(*before) as u16)
    }

    /// Whether so many pulses can have come that equal numbers can differ by a whole turn of
    /// the counter.
    fn can_have_wrapped(&self) -> bool {
        let began = self.count_before.get();
        began.is_some_and(|(began, _)| {
            began.elapsed().as_secs_f64() * self.frame_rate_hz >= PULSES_WITHOUT_WRAP
        })
    }

    fn deliver_groups(&self, pool: &CameraPool, group_limit: Duration) {
        let copying = Copying::new(pool.layout());
        let result: Result<(), Box<CaptureFault>> = thread::scope(|scope| {
            let helpers = copying.start_helpers(scope);
            let _helpers = helpers.map_err(|error| boxed(CameraError::failed(error)))?;
            let mut boundary = None;
            while self.deliver_group(pool, group_limit, &copying, &mut boundary)? {
                if let Some(Boundary { groups, .. }) = &mut boundary {
                    *groups = groups.saturating_sub(1);
                }
            }
            Ok(())
        });
        if let Err(fault) = result
            && self.report(*fault)
        {
            // Nobody takes the images any more. If this fails or takes too long, the alarm
            // is raised.
            let _ = self.shared.outputs.turn_off(Output::Pulses);
        }
    }

    /// Returns false if the start reports it, which also stops the pulses.
    fn report(&self, fault: CaptureFault) -> bool {
        let mut phase = self.phase();
        if matches!(*phase, Phase::Starting) {
            *phase = Phase::Failed(start_error(&fault));
            return false;
        }
        // The last counts have an image of the fault only if the fault is not sent, so
        // no reading may come in between.
        let mut sent = self.sent();
        sent.is_uncertain |= fault.images().any(|(_, image)| image.number.is_none());
        if !sent.is_final {
            for (camera, _) in fault.images() {
                let images = sent.images.entry(camera).or_default();
                images.in_hand = 0;
                images.reported += 1;
            }
            self.shared.out.send(FromCameras::Fault(self.id, fault));
        }
        *phase = Phase::Reported;
        true
    }

    /// Sends the next group. Returns false if the capture ended before that. After
    /// an error nothing says any more which images belong together.
    fn deliver_group<'a>(
        &'a self,
        pool: &'a CameraPool,
        limit: Duration,
        copying: &Copying<'a, C::Image<'a>>,
        boundary: &mut Option<Boundary>,
    ) -> Result<bool, Box<CaptureFault>> {
        // All cameras come before the first copy. A copy in between would delay
        // the later cameras and make their driver buffers run out.
        let Received {
            images,
            mut frames,
            mut failures,
            has_ended,
        } = self.receive_group(limit, boundary).map_err(boxed)?;
        if has_ended || images.is_empty() {
            return failures.into_result().map(|()| !has_ended);
        }
        if frames
            .values()
            .all(|frame| matches!(frame, Frame::Delivered(_)))
        {
            self.has_first_images.store(true, SeqCst);
        }

        // Until a slot is free the images stay in the buffers of the driver, so a
        // short delay of the recorder loses nothing. A failure must not wait for
        // long, and without a slot its images stay in the count of the queued ones.
        let give_up = failures.any().then(|| Instant::now() + limit);
        let mut timing = (C::SUPPORTS_COPY_TIMING && self.cameras.measure_copies()).then(|| {
            crate::DeliveryTiming {
                requested: MonotonicNanos::now().0,
                ..crate::DeliveryTiming::default()
            }
        });
        let slot = self.shared.slots.begin(
            pool,
            || self.ending() || give_up.is_some_and(|give_up| Instant::now() >= give_up),
            || {
                if let Some(timing) = &mut timing {
                    timing.retries += 1;
                    timing.last_retry = MonotonicNanos::now().0;
                }
            },
        );
        let slot = match slot {
            Ok(Some(slot)) => slot,
            Ok(None) => return failures.into_result().map(|()| false),
            Err(error) => {
                failures.add(CameraError::failed(error));
                return failures.into_result().map(|()| false);
            }
        };
        if let Some(timing) = &mut timing {
            timing.started = MonotonicNanos::now().0;
        }
        let Copied {
            slot,
            images,
            failed,
        } = copying.copy(slot, images);
        if let Some(timing) = &mut timing {
            timing.ended = MonotonicNanos::now().0;
        }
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
        if let Some(timing) = &mut timing {
            timing.finishing = MonotonicNanos::now().0;
        }
        let group = CompletedGroup {
            slot: slot.finish(),
            frames,
            finished: MonotonicNanos::now(),
        };
        if let Some(mut timing) = timing {
            timing.finished = group.finished.0;
            self.cameras.copied_group(self.id, timing, &group.frames);
        }
        self.shared.out.send(FromCameras::Group(self.id, group));
        // Those that failed stay in hand until the fault is sent.
        for camera in delivered {
            let images = sent.images.entry(camera).or_default();
            images.in_hand = 0;
            images.reported += 1;
        }
        drop(sent);
        failures.into_result().map(|()| true)
    }

    /// Takes one image of each camera, unless the capture ends before.
    fn receive_group(
        &self,
        limit: Duration,
        boundary: &mut Option<Boundary>,
    ) -> Result<Received<C::Image<'_>>, CameraError> {
        let mut group = Received {
            images: BTreeMap::new(),
            frames: BTreeMap::new(),
            failures: Failures::default(),
            has_ended: false,
        };
        let began = Instant::now();
        let mut deadline = None;
        for &camera in &self.names {
            let asked = MonotonicNanos::now();
            let image = loop {
                if self.pause_reader.load(SeqCst) {
                    self.reader_paused.store(true, SeqCst);
                    while self.pause_reader.load(SeqCst) && !self.ending() {
                        thread::sleep(Duration::from_millis(1));
                    }
                    self.reader_paused.store(false, SeqCst);
                }
                if self.ending() {
                    group.has_ended = true;
                    return Ok(group);
                }
                if deadline.is_none() {
                    self.find_boundary(boundary);
                }
                let now = Instant::now();
                let wait_until = deadline.map_or(now + CHECK_INTERVAL, |deadline: Instant| {
                    deadline.min(now + CHECK_INTERVAL)
                });
                let image = self.cameras.wait_image(camera, wait_until);
                let image = match image {
                    Ok(None) => Ok(None),
                    Ok(Some(image)) => Ok(Some((self.take_in_hand(camera), image))),
                    Err(error) => {
                        self.take_in_hand(camera);
                        Err(error)
                    }
                };
                self.calls.fetch_add(1, SeqCst);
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
                Ok(Some((received, image))) => {
                    let waited = Duration::from_nanos(received.0.saturating_sub(asked.0));
                    let facts = image.facts().received_at(received, waited);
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
                    group.failures.images.insert(camera, image.clone());
                    Frame::Failed(image)
                }
            };
            group.frames.insert(camera, frame);
        }
        Ok(group)
    }

    /// Called between groups, with no image in hand. After sending a batch, check again
    /// for groups that arrived while it was being copied. Never wait here for a drain.
    fn find_boundary(&self, boundary: &mut Option<Boundary>) {
        let request = self.shared.boundary.take(self.id).or_else(|| {
            boundary
                .take_if(|batch| batch.groups == 0)
                .map(|batch| batch.request)
        });
        let Some(request) = request else {
            return;
        };
        // If a driver cannot answer, leave the recorder to time out the request.
        let groups = self.names.iter().try_fold(u64::MAX, |fewest, &camera| {
            self.cameras
                .waiting_images(camera)
                .map(|count| fewest.min(count))
        });
        *boundary = match groups {
            Ok(0) => {
                self.send(FromCameras::BoundaryFound {
                    capture: self.id,
                    request,
                });
                None
            }
            Ok(groups) => Some(Boundary { request, groups }),
            Err(_) => None,
        };
    }

    fn take_in_hand(&self, camera: CameraName) -> MonotonicNanos {
        let now = MonotonicNanos::now();
        let mut sent = self.sent();
        sent.images.entry(camera).or_default().take_in_hand(now)
    }

    fn other_image_waits(&self, camera: CameraName) -> Result<bool, CameraError> {
        for &other in &self.names {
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
                self.send(FromCameras::Pulses(
                    self.id,
                    PulseReading {
                        began,
                        ended: MonotonicNanos::now(),
                        count,
                    },
                ));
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
            self.report_counters(ended);
            if ended {
                return;
            }
        }
    }

    fn report_counters(&self, is_last: bool) {
        let at = MonotonicNanos::now();
        let cameras = self.names.iter();
        let cameras = cameras.map(|&camera| (camera, self.cameras.counters(camera)));
        let cameras = cameras.collect();
        let report = FromCameras::Counters(self.id, CounterReport { at, cameras });
        let mut sent = self.sent();
        if !sent.is_final {
            self.shared.out.send(report);
            sent.has_last_counters = is_last;
            if !is_last {
                sent.counters_reported = Some(Instant::now());
            }
        }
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

/// A refused Start has only one error and no separate fault message.
/// Keep single errors and errors with a special meaning unchanged.
fn start_error(fault: &CaptureFault) -> CameraError {
    if !matches!(fault.error(), CameraError::Failed(_)) || fault.images().nth(1).is_none() {
        return fault.error().clone();
    }
    let images = fault.images().map(|(camera, image)| {
        let number = image
            .number
            .map_or_else(|| "number unknown".to_owned(), |n| n.to_string());
        // Leave room for all four cameras and a possible failure to stop pulses.
        let reason = image.error.to_string();
        format!("{camera} image {number} ({reason:.80})")
    });
    CameraError::failed(images.collect::<Vec<_>>().join(", "))
}

fn boxed(error: CameraError) -> Box<CaptureFault> {
    Box::new(error.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: Duration = Duration::from_micros(3090);

    #[test]
    fn only_a_repeated_settled_reading_can_prove_the_last_transfer() {
        let reading = |received, queued| BoundaryReading {
            cameras: [(
                CameraName::Camera1,
                Deliveries {
                    received,
                    queued: Ok(queued),
                },
            )]
            .into(),
            pulse_count: Ok(11),
        };
        let stopped = Instant::now();
        let finish = |quiet, reading| {
            Counts {
                began: stopped,
                reading,
                all_answered: false,
                is_uncertain: false,
                has_all: true,
            }
            .final_boundaries(stopped, quiet)
        };

        // A transfer moved from the queue to delivered during the count.
        // Ten delivered and the same tenth image still counted as queued
        // appeared to account for eleven pulses at the deadline.
        let provisional = QuietBoundaries {
            earlier: Some(reading(9, 1)),
            later: reading(10, 1),
            is_none_on_its_way: true,
            is_complete: true,
        };
        assert!(!finish(provisional, reading(10, 0)).is_none_on_its_way);

        let quiet = QuietBoundaries {
            earlier: Some(reading(11, 0)),
            later: reading(11, 0),
            is_none_on_its_way: true,
            is_complete: true,
        };
        assert!(finish(quiet.clone(), reading(11, 0)).settled());
        let mut changed = reading(11, 0);
        changed.pulse_count = Ok(12);
        assert!(!finish(quiet.clone(), changed).is_none_on_its_way);
        let mut failed = reading(11, 0);
        failed.pulse_count = Err(CameraError::failed("no final count"));
        assert!(!finish(quiet, failed).is_none_on_its_way);
    }

    #[test]
    fn a_boundary_request_belongs_to_one_capture() {
        let boundary = BoundaryRequest::default();
        boundary.ask(1, 7);
        assert_eq!(boundary.take(2), None);
        boundary.ask(2, 8);
        assert_eq!(boundary.take(1), None);
        assert_eq!(boundary.take(2), Some(8));
        assert_eq!(boundary.take(2), None);
    }

    #[test]
    fn readings_that_are_a_little_late_keep_their_average_interval() {
        let begin = Instant::now();
        let late = Duration::from_micros(100);
        let last = (0..1000).fold(begin, |due, _| {
            next_reading(due, due + late, INTERVAL).unwrap()
        });
        assert_eq!(last - begin, 1000 * INTERVAL);
    }

    /// Whoever compares an image with the pulses finds it by its time.
    #[test]
    fn no_two_images_of_a_camera_have_the_same_time() {
        let mut camera = Delivered::default();
        let clock = [70, 70, 70, 71, 90];
        let times = clock.map(|now| camera.take_in_hand(MonotonicNanos(now)).0);
        assert_eq!(times, [70, 71, 72, 73, 90]);
    }

    #[test]
    fn missed_readings_are_not_made_up_for() {
        let due = Instant::now();
        let now = due + 7 * INTERVAL / 2;
        assert_eq!(next_reading(due, now, INTERVAL), Some(now + INTERVAL));
        assert_eq!(next_reading(due, now, Duration::MAX), None);
    }
}
