use std::{
    collections::BTreeMap,
    io,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
        mpsc::{RecvTimeoutError, Sender, channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{
    BoundaryReading, CameraError, CaptureFault, CompletedGroup, CounterReport, Deliveries, Frame,
    FromCameras, MonotonicNanos, PulseReading, QuietBoundaries, StartCapture,
};
use cam_recorder_images::CameraPool;
use cam_recorder_model::CameraName;

use crate::{
    Cameras, CapturedImage,
    copying::{Copied, Copying},
    first_pulses::FirstPulses,
    front_input,
    session::Shared,
    spawn,
};

/// How often a thread that waits for the next group looks whether it should stop.
const CHECK_INTERVAL: Duration = Duration::from_millis(5);
const COUNTER_INTERVAL: Duration = Duration::from_secs(1);
/// How long a start waits at most until the first pulses are answered. At a rate
/// that needs longer, a camera that skips pulses is a fault instead.
const FIRST_PULSES_LIMIT: Duration = Duration::from_secs(1);

/// The threads between a start and a stop of the acquisition.
///
/// Dropping it only asks the threads to end. [`Self::end`] waits for them.
#[derive(Debug)]
pub struct Capture<C: Cameras> {
    context: Arc<Context<C>>,
    threads: Vec<JoinHandle<()>>,
    /// Dropping them ends the threads that read counters at once.
    readings: Vec<Sender<()>>,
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
    deliveries: Mutex<BTreeMap<CameraName, Delivered>>,
    /// Counts how often the capture thread began to wait with nothing in hand.
    waits: AtomicU64,
    /// Since when images have to come, while pulses do.
    pulses_since: Mutex<Option<Instant>>,
}

/// Images of one camera since the start.
#[derive(Clone, Copy, Debug, Default)]
struct Delivered {
    sent: u64,
    /// Taken from the driver and not sent yet.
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
        let deliveries = shapes.map(|(camera, _)| (camera, Delivered::default()));
        let context = Arc::new(Context {
            cameras: Arc::clone(cameras),
            phase: Mutex::new(Phase::Starting),
            shared: Arc::clone(shared),
            deliveries: Mutex::new(deliveries.collect()),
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
            readings: Vec::new(),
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
        self.spawn_reading("read counters", COUNTER_INTERVAL, Context::report_counters)?;
        self.spawn_reading(
            "read pulses",
            request.pulse_reading_interval,
            Context::report_pulses,
        )?;
        if request.watch_front_input {
            self.spawn("read front input", |context| {
                let stopped = || context.ending();
                front_input::watch(&*context.cameras, stopped, &context.shared.out);
            })?;
        }
        Ok(())
    }

    /// Calls `read` before anything else happens, then in this interval and once more
    /// at the end.
    fn spawn_reading(
        &mut self,
        name: &str,
        interval: Duration,
        read: fn(&Context<C>),
    ) -> io::Result<()> {
        let (end, ended) = channel::<()>();
        self.readings.push(end);
        read(&self.context);
        let mut next = Instant::now();
        self.spawn(name, move |context| {
            loop {
                // A reading that took too long is not made up for.
                next = (next + interval).max(Instant::now());
                let rest = next.saturating_duration_since(Instant::now());
                let ended = ended.recv_timeout(rest) != Err(RecvTimeoutError::Timeout);
                read(context);
                if ended {
                    return;
                }
            }
        })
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
        let mut earlier = self.context.boundary();
        loop {
            // An image that was just taken is in no count for a moment. If the
            // capture thread begins to wait between the readings, it was not
            // stuck in this moment during both.
            let waits = self.context.waits.load(SeqCst);
            if !self.context.sleep(self.context.quiet) {
                return QuietBoundaries {
                    earlier: None,
                    later: earlier,
                };
            }
            let counted = self.context.waits.load(SeqCst) != waits || capture_ended();
            let boundaries = QuietBoundaries {
                earlier: Some(earlier),
                later: self.context.boundary(),
            };
            if (boundaries.settled() && counted) || Instant::now() >= give_up {
                return boundaries;
            }
            earlier = boundaries.later;
        }
    }

    /// Says whether pulses come now. While they do, silence of all cameras is a fault.
    /// Call this after they have started and before they stop.
    pub fn expect_images(&self, expected: bool) {
        *self.context.pulses_since() = expected.then(Instant::now);
    }

    /// Fails if the capture has failed.
    pub fn check(&self) -> Result<(), CameraError> {
        match &*self.context.phase() {
            Phase::Failed(error) => Err(error.clone()),
            Phase::Starting | Phase::Started => Ok(()),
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
        self.context
            .shared
            .out
            .send(FromCameras::Started(Ok(boundaries)));
        Ok(())
    }

    /// Ends all threads. Afterwards no image is held.
    pub fn end(mut self) {
        self.context.ending.store(true, SeqCst);
        self.readings.clear();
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

    fn pulses_since(&self) -> MutexGuard<'_, Option<Instant>> {
        // It only ever changes as a whole.
        self.pulses_since
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn deliveries(&self) -> MutexGuard<'_, BTreeMap<CameraName, Delivered>> {
        // Every change is complete before anything can panic.
        self.deliveries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn boundary(&self) -> BoundaryReading {
        // Images only move from the driver to this process, so reading in this
        // order can count one twice but cannot leave one out.
        let cameras = self.pool.layout().shapes();
        let waiting = cameras.map(|(camera, _)| (camera, self.cameras.waiting_images(camera)));
        let waiting: Vec<_> = waiting.collect();
        let delivered = self.deliveries().clone();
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
        let result: Result<(), CaptureFault> = thread::scope(|scope| {
            let helpers = copying.start_helpers(scope);
            let _helpers = helpers.map_err(CameraError::failed)?;
            while self.deliver_group(group_limit, &copying, &mut first)? {}
            Ok(())
        });
        if let Err(error) = result {
            let mut phase = self.phase();
            match *phase {
                Phase::Starting => *phase = Phase::Failed(error.error().clone()),
                Phase::Started | Phase::Failed(_) => {
                    self.shared.out.send(FromCameras::Fault(error));
                }
            }
        }
    }

    /// Sends the next group. Returns false if the capture ended before that. After
    /// an error nothing says any more which images belong together.
    fn deliver_group<'a>(
        &'a self,
        limit: Duration,
        copying: &Copying<'a, C::Image<'a>>,
        first: &mut FirstPulses,
    ) -> Result<bool, CaptureFault> {
        // All cameras come before the first copy. A copy in between would delay
        // the later cameras and make their driver buffers run out.
        let Some(Received {
            images,
            mut frames,
            mut result,
        }) = self.receive_group(limit)?
        else {
            return Ok(false);
        };
        if images.is_empty() {
            return result.map(|()| true);
        }
        let pulse_count = self.cameras.pulse_count().ok();
        for (&camera, frame) in &frames {
            if let Frame::Delivered(facts) = frame {
                first.add(camera, facts)?;
            }
        }
        if first.are_confirmed() {
            self.confirmed.store(true, SeqCst);
        }

        // Until a slot is free the images stay in the buffers of the driver, so a
        // short delay of the recorder loses nothing.
        let slot = self.shared.slots.begin(&self.pool, || self.ending());
        let Some(slot) = slot.map_err(CameraError::failed)? else {
            return Ok(false);
        };
        let Copied {
            slot,
            images,
            failed,
        } = copying.copy(slot, images);
        for (camera, image) in failed {
            let fault = image.clone();
            result = result.and(Err(CaptureFault::Image {
                camera,
                image: fault,
            }));
            frames.insert(camera, Frame::Failed(image));
        }
        let slot = slot.finish();
        for (_, image) in images {
            result = result.and(image.release().map_err(CaptureFault::from));
        }
        let delivered: Vec<_> = frames
            .iter()
            .filter(|(_, frame)| matches!(frame, Frame::Delivered(_)))
            .map(|(&camera, _)| camera)
            .collect();
        self.shared.out.send(FromCameras::Group(CompletedGroup {
            slot,
            frames,
            pulse_count,
            finished: MonotonicNanos::now(),
        }));
        let mut deliveries = self.deliveries();
        for (camera, deliveries) in &mut *deliveries {
            deliveries.in_hand = 0;
            deliveries.sent += u64::from(delivered.contains(camera));
        }
        result.map(|()| true)
    }

    /// Takes one image of each camera, or returns `None` if the capture ends.
    fn receive_group(
        &self,
        limit: Duration,
    ) -> Result<Option<Received<C::Image<'_>>>, CaptureFault> {
        let mut group = Received {
            images: BTreeMap::new(),
            frames: BTreeMap::new(),
            result: Ok(()),
        };
        let began = Instant::now();
        let mut deadline = None;
        for (camera, _) in self.pool.layout().shapes() {
            let image = loop {
                if self.ending() {
                    return Ok(None);
                }
                if group.images.is_empty() {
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
                    return Err(CameraError::failed(error).into());
                }
            };
            deadline = deadline.or_else(|| Some(Instant::now() + limit));
            let frame = match image {
                Ok(Some(image)) => {
                    let facts = image.facts().received_now();
                    if let Some(deliveries) = self.deliveries().get_mut(&camera) {
                        deliveries.in_hand = 1;
                    }
                    group.images.insert(camera, image);
                    Frame::Delivered(facts)
                }
                Ok(None) => {
                    let limit = limit.as_secs_f64() * 1e3;
                    let error = CameraError::failed(format_args!(
                        "{camera} delivered no image within {limit:.0} ms after the others"
                    ));
                    group.fail(error.into());
                    Frame::Missing
                }
                // Without another image there is no group to wait for.
                Err(image) if group.images.is_empty() && !self.other_image_waits(camera)? => {
                    return Err(CaptureFault::Image { camera, image });
                }
                Err(image) => {
                    group.fail(CaptureFault::Image {
                        camera,
                        image: image.clone(),
                    });
                    Frame::Failed(image)
                }
            };
            group.frames.insert(camera, frame);
        }
        Ok(Some(group))
    }

    fn other_image_waits(&self, camera: CameraName) -> Result<bool, CameraError> {
        for (other, _) in self.pool.layout().shapes() {
            if other != camera && self.cameras.waiting_images(other)? > 0 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn report_pulses(&self) {
        let before = MonotonicNanos::now();
        let count = self.cameras.pulse_count().ok();
        let reading = PulseReading { before, count };
        self.shared.out.send(FromCameras::Pulses(reading));
    }

    fn report_counters(&self) {
        let at = MonotonicNanos::now();
        let cameras = self.pool.layout().shapes();
        let cameras = cameras.map(|(camera, _)| (camera, self.cameras.counters(camera)));
        self.shared.out.send(FromCameras::Counters(CounterReport {
            at,
            cameras: cameras.collect(),
        }));
    }
}

struct Received<I> {
    images: BTreeMap<CameraName, I>,
    frames: BTreeMap<CameraName, Frame>,
    /// The first failure.
    result: Result<(), CaptureFault>,
}

impl<I> Received<I> {
    fn fail(&mut self, error: CaptureFault) {
        if self.result.is_ok() {
            self.result = Err(error);
        }
    }
}
