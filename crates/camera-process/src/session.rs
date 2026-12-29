use std::{
    collections::BTreeMap,
    mem,
    os::unix::net::UnixStream,
    sync::{
        Arc,
        mpsc::{Receiver, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{
    CameraError, CaptureEnd, CaptureStart, ExitReason, FromCameras, Inventory, LINK_ERRORS_LIMIT,
    LinkErrorRise, MOST_IMAGE_BYTES, MessageReader, OpenRefusal, OpenRequest, Opened, PulseReading,
    QuietBoundaries, ReadError, ReleaseReport, StartCapture, StopCapture, SwitchError, Switched,
    ToCameras,
};
use cam_recorder_images::{
    CameraPool, ImageShape, SlotLayout,
    phases::{self, Phase},
};
use cam_recorder_model::CameraName;

use crate::{
    CameraDriver, Cameras, OpenFailure,
    acknowledgement::Command,
    alarm::Alarm,
    capture::{BoundaryRequest, Capture, LastCounts},
    link_errors::{self, AllCounts, LinkErrorCounts},
    outbox::Outbox,
    outputs::{NotOn, Output, Outputs},
    slots::{Handover, Slots},
};

/// How long the last messages may take to reach the system after an alarm.
const FLUSH_LIMIT: Duration = Duration::from_secs(1);
/// How long images may still arrive before the pulses of a capture start, and how long it may
/// take after that until it is known that none came.
const BASELINE_LIMIT: Duration = Duration::from_secs(1);

/// Only the acknowledgement replies include the times of the switch.
fn untimed(result: Result<Switched, SwitchError>) -> Result<(), CameraError> {
    result.map(drop).map_err(|failure| failure.error)
}

/// A report has one result for several driver calls. Keep an individual error
/// intact. When more fail, leave room for every step even with long vendor text.
fn release_result<const N: usize>(
    steps: [(&str, Result<(), CameraError>); N],
) -> Result<(), CameraError> {
    let mut failures = steps
        .into_iter()
        .filter_map(|(step, result)| result.err().map(|error| (step, error)))
        .peekable();
    let Some((step, error)) = failures.next() else {
        return Ok(());
    };
    if failures.peek().is_none() {
        return Err(error);
    }
    // At most three calls share a 2000-byte error field.
    let messages = std::iter::once((step, error))
        .chain(failures)
        .map(|(step, error)| {
            let mut text = error.to_string();
            text.truncate(text.floor_char_boundary(600));
            format!("{step}: {text}")
        })
        .collect::<Vec<_>>();
    Err(CameraError::failed(messages.join(", ")))
}

/// What the main thread does, in the order it was asked.
#[derive(Debug)]
pub enum Work {
    Survey(OpenRequest),
    Open(OpenRequest),
    Start(u64, StartCapture, Option<Handover>),
    /// A start that arrived while a stop was pending must still be refused
    /// when the main thread gets to it.
    StartDuringStop(u64),
    Stop(u64, StopCapture),
    ReturnPool(Option<Handover>),
    Close,
    /// The alarm was raised.
    End,
}

/// What several threads use.
#[derive(Debug)]
pub struct Shared {
    pub alarm: Arc<Alarm>,
    pub out: Outbox,
    pub outputs: Arc<Outputs>,
    pub slots: Slots,
    pub boundary: BoundaryRequest,
    pub acknowledgement: Sender<Command>,
}

impl Shared {
    /// Stop or Close can arrive while a restart waits, or during a driver
    /// call. Never hold the contact lock across a call to the cameras.
    pub(super) fn check_start(&self) -> Result<(), CameraError> {
        if self.alarm.raised().is_some() {
            return Err(not_now("the camera process is ending"));
        }
        let contact = self.out.contact();
        if contact.is_stopping() || contact.is_closing() {
            return Err(not_now("the capture was stopped before the first pulse"));
        }
        Ok(())
    }
}

/// What no driver has to check. It divides by the frame rate. It reserves memory for the images before it knows whether
/// it gets them. And two names for one camera would share its settings.
fn check(request: &OpenRequest) -> Result<(), CameraError> {
    let rate = request.hardware.frame_rate_hz;
    if !(rate.is_finite() && rate > 0.0) {
        return Err(CameraError::failed(format_args!(
            "a frame rate of {rate} Hz is not possible"
        )));
    }
    let mut names = BTreeMap::new();
    for (name, camera) in &request.cameras {
        if let Some(other) = names.insert(&camera.hardware_id, name) {
            return Err(CameraError::failed(format_args!(
                "{other} and {name} are the same camera {}",
                camera.hardware_id
            )));
        }
        let region = camera.settings.readout_region;
        let shape = ImageShape::new(region, request.pixel_format);
        if !shape.is_ok_and(|shape| shape.bytes() <= MOST_IMAGE_BYTES) {
            return Err(CameraError::failed(format_args!(
                "an image of {name} with {} x {} pixels is larger than {} MiB",
                region.width(),
                region.height(),
                MOST_IMAGE_BYTES >> 20
            )));
        }
    }
    Ok(())
}

fn not_now(text: &str) -> CameraError {
    CameraError::NotPossibleNow(text.to_owned())
}

/// Reads all messages of the recorder.
///
/// Everything that needs the cameras goes to another thread, so grants arrive
/// while a camera setting takes long.
pub fn read(socket: &UnixStream, shared: &Shared, work: &Sender<Work>) {
    let mut reader = MessageReader::new();
    let mut latest = 0;
    let wrong = |text: &dyn std::fmt::Display| {
        shared.alarm.raise_with(ExitReason::WrongMessage, text);
    };
    loop {
        let message = reader.read(socket);
        let mut is_stopping = false;
        if let Ok(Some(message)) = &message {
            // Close the output gate before registering Close. A concurrent
            // Start may already have passed its last contact check.
            if matches!(message, ToCameras::Close) {
                shared.outputs.closing();
            }
            // The lock is not held while the text is written, which can block. The watch
            // needs this lock.
            let accepted = {
                let mut contact = shared.out.contact();
                is_stopping = contact.is_stopping();
                contact.received(message, Instant::now())
            };
            match accepted {
                Ok(true) => {}
                Ok(false) => continue,
                Err(text) => return wrong(&text),
            }
        }
        let request = match message {
            Ok(Some(ToCameras::Survey(request))) => Work::Survey(request),
            Ok(Some(ToCameras::Open(request))) => Work::Open(request),
            Ok(Some(ToCameras::Start(id, request))) => {
                if id <= latest {
                    return wrong(&"the capture number did not increase");
                }
                latest = id;
                if is_stopping {
                    Work::StartDuringStop(id)
                } else {
                    Work::Start(id, request, shared.slots.handover())
                }
            }
            Ok(Some(ToCameras::Stop(request))) => Work::Stop(latest, request),
            Ok(Some(ToCameras::ReturnPool)) => Work::ReturnPool(shared.slots.handover()),
            Ok(Some(ToCameras::Close)) => {
                let _ = shared.acknowledgement.send(Command::End);
                Work::Close
            }
            Ok(Some(ToCameras::PulseAcknowledgement { length })) => {
                // Its thread ends only after a request to close, and then no pulse follows.
                let _ = shared.acknowledgement.send(Command::Pulse(length));
                continue;
            }
            Ok(Some(ToCameras::LowerAcknowledgement)) => {
                let _ = shared.acknowledgement.send(Command::Lower);
                continue;
            }
            Ok(Some(ToCameras::Grants(grants))) => {
                if let Err(error) = shared.slots.add(grants) {
                    return wrong(&error);
                }
                continue;
            }
            Ok(Some(ToCameras::TakePool { handover })) => {
                if shared.slots.handover().is_some() {
                    return wrong(&"image slots arrived before the previous ones were returned");
                }
                match CameraPool::receive_from(socket) {
                    Ok(pool) => shared.slots.set(handover, pool),
                    Err(error) => return wrong(&error),
                }
                shared.out.contact().received_pool(Instant::now());
                shared.out.send(FromCameras::PoolTaken { handover });
                continue;
            }
            Ok(Some(ToCameras::FindBoundary { capture, request })) => {
                shared.boundary.ask(capture, request);
                continue;
            }
            // It has told the contact everything that it says.
            Ok(Some(ToCameras::Alive { .. })) => continue,
            Ok(None) | Err(ReadError::CutOff | ReadError::Io(_)) => {
                return shared.alarm.raise(ExitReason::RecorderGone);
            }
            Err(error) => return wrong(&error),
        };
        // The main thread ends only together with the process.
        let _ = work.send(request);
    }
}

/// The hardware from the first request until the end of the process.
pub struct Session<D: CameraDriver> {
    shared: Arc<Shared>,
    /// The thread that switches the acknowledgement, until it has ended.
    acknowledgement: Option<JoinHandle<()>>,
    state: State<D>,
}

enum State<D: CameraDriver> {
    Unopened(D),
    Surveyed {
        request: OpenRequest,
        board: D::Survey,
    },
    Open(Open<D::Cameras>),
    /// Contains what is known about the outputs.
    Released(Option<ReleaseReport>),
}

struct Open<C: Cameras> {
    cameras: Arc<C>,
    /// What the applied settings need.
    layout: Option<SlotLayout>,
    /// As applied.
    frame_rate_hz: f64,
    shortest_quiet: Duration,
    shortest_group_limit: Duration,
    acquisition: Acquisition<C>,
    restart: Restart,
    /// Read before the pulses of the last capture.
    link_errors: AllCounts,
    /// The last reading of them, which can still be under way.
    reading_link_errors: Option<JoinHandle<()>>,
}

/// The next acquisition and its link diagnostics must not disturb a
/// transfer from the previous capture, even if Stop had a short deadline.
enum Restart {
    Ready,
    After(Instant),
    PulsesUnknown,
}

impl Restart {
    fn after_stop(&mut self, off: Option<Instant>, quiet: bool) {
        match off {
            None => *self = Self::PulsesUnknown,
            // A retry of Stop can return the same cached counts. The
            // original deadline still applies until the next acquisition.
            Some(at) if !quiet && matches!(self, Self::Ready) => {
                *self = Self::After(at + QuietBoundaries::LATEST_IMAGE);
            }
            Some(_) => {}
        }
    }

    // A failed Start can have emitted pulses. There are no final
    // counts to rule out transfers when this capture is abandoned.
    fn start_failed(
        &mut self,
        error: CameraError,
        off: Result<Switched, SwitchError>,
    ) -> CameraError {
        self.after_stop(off.is_ok().then(Instant::now), false);
        match off {
            Ok(_) => error,
            Err(off) => CameraError::failed(format_args!(
                "{error}, and the pulses may still run because {}",
                off.error
            )),
        }
    }

    /// Close may be the only stop. Once pulses are off, a replacement
    /// process must observe the same quiet interval as a local restart.
    fn release_after(&self, capturing: bool) -> Option<Instant> {
        match *self {
            Self::Ready if !capturing => None,
            Self::After(until) => Some(until),
            Self::Ready | Self::PulsesUnknown => {
                Some(Instant::now() + QuietBoundaries::LATEST_IMAGE)
            }
        }
    }

    fn wait(&mut self, shared: &Shared) -> Result<(), CameraError> {
        let until = match *self {
            Self::Ready => return Ok(()),
            Self::PulsesUnknown => return Err(not_now("the pulses may still run")),
            Self::After(until) => until,
        };
        loop {
            // Even if this thread slept across the deadline, check for
            // cancellation after observing that it has elapsed.
            let rest = until.saturating_duration_since(Instant::now());
            shared.check_start()?;
            if rest.is_zero() {
                *self = Self::Ready;
                return Ok(());
            }
            thread::sleep(rest.min(Duration::from_millis(5)));
        }
    }
}

/// What the cameras do, as far as a start and a stop are concerned.
enum Acquisition<C: Cameras> {
    Stopped,
    /// A failed start left no reader, but stopping the acquisition failed.
    /// Only release may retry. A later success cannot undo this failure.
    Abandoned(CameraError),
    /// It runs for this capture, or could not be stopped after it.
    Captured(Box<Capture<C>>),
}

impl<D: CameraDriver> Session<D> {
    pub fn new(driver: D, shared: Arc<Shared>, acknowledgement: JoinHandle<()>) -> Self {
        Self {
            shared,
            acknowledgement: Some(acknowledgement),
            state: State::Unopened(driver),
        }
    }

    /// Does all work and ends the process.
    pub fn run(&mut self, work: &Receiver<Work>) -> ! {
        while self.shared.alarm.raised().is_none()
            && let Ok(work) = work.recv()
        {
            let answer = match work {
                Work::Survey(request) => {
                    FromCameras::Surveyed(phases::measure("helper-survey", None, || {
                        self.survey(request)
                    }))
                }
                Work::Open(request) => {
                    FromCameras::Opened(phases::measure("helper-open", None, || {
                        self.open(&request)
                    }))
                }
                Work::Start(id, request, handover) => {
                    let started = phases::measure("helper-start", None, || {
                        self.start(id, request, handover.as_ref())
                    });
                    match started {
                        // The capture has sent the answer.
                        Ok(()) => continue,
                        Err(error) => FromCameras::Started(id, Err(error)),
                    }
                }
                Work::StartDuringStop(id) => FromCameras::Started(
                    id,
                    Err(not_now(
                        "the request to stop the capture before has no answer yet",
                    )),
                ),
                Work::Stop(latest, request) => {
                    // A refused start can leave an earlier capture running.
                    let (id, end) = match self.stop(request) {
                        Ok((id, end)) => (id, Ok(end)),
                        Err(error) => (latest, Err(error)),
                    };
                    // Counters can be read only while nothing crosses the connection.
                    let is_silent = end.as_ref().ok().map(|end| {
                        end.triggers_stopped.is_ok()
                            && end.boundaries.is_none_on_its_way
                            && end.acquisition_stopped.is_ok()
                    });
                    self.shared.out.send(FromCameras::Stopped(id, end));
                    match (is_silent, &mut self.state) {
                        (Some(is_silent), State::Open(open)) => {
                            let errors = open.link_errors_since_start(&self.shared.out, is_silent);
                            FromCameras::LinkErrors(id, errors)
                        }
                        _ => continue,
                    }
                }
                Work::ReturnPool(handover) => FromCameras::PoolReturned {
                    result: self.return_pool(handover.as_ref()),
                    handover: handover.map(|pool| pool.number),
                },
                Work::Close | Work::End => break,
            };
            self.shared.out.send(answer);
        }
        let report = self.release();
        self.shared.out.send(FromCameras::Closed(report));
        let Shared { alarm, out, .. } = &*self.shared;
        let reason = match alarm.raised() {
            // It has finished only if the recorder gets every message.
            None if out.flush(None) => ExitReason::Finished,
            None => alarm.raised().unwrap_or(ExitReason::RecorderNotReading),
            Some(ExitReason::RecorderGone) => ExitReason::RecorderGone,
            Some(reason) => {
                out.flush(Some(FLUSH_LIMIT));
                reason
            }
        };
        self.shared.outputs.exit(reason)
    }

    fn survey(&mut self, request: OpenRequest) -> Result<Inventory, CameraError> {
        // Even a request with an impossible image size must ground outputs
        // left on by an earlier process. Only Open passes settings to the driver.
        let State::Unopened(driver) = mem::replace(&mut self.state, State::Released(None)) else {
            unreachable!("only the first request may survey the board");
        };
        // A surveyed board stays under the opening watchdog until Open or Close.
        self.shared.outputs.opening();
        match driver.survey() {
            Ok((board, inventory)) => match crate::report::survey(inventory) {
                Ok(inventory) => {
                    self.state = State::Surveyed { request, board };
                    Ok(inventory)
                }
                Err(error) => {
                    self.not_opened(Some(D::close_survey(board)));
                    Err(error)
                }
            },
            Err(failure) => {
                self.not_opened(failure.released.map(|report| *report));
                Err(failure.error)
            }
        }
    }

    fn not_opened(&mut self, released: Option<ReleaseReport>) {
        self.shared.outputs.not_opened(released.as_ref());
        self.state = State::Released(released);
    }

    fn open(&mut self, request: &OpenRequest) -> Result<Opened, OpenRefusal> {
        let opening = match mem::replace(&mut self.state, State::Released(None)) {
            State::Unopened(driver) => {
                if let Err(error) = check(request) {
                    self.state = State::Unopened(driver);
                    return Err(error.into());
                }
                self.shared.outputs.opening();
                driver.open(request)
            }
            State::Surveyed {
                request: original,
                board,
            } => {
                let allowed = if request == &original {
                    check(request).and_then(|()| self.shared.check_start())
                } else {
                    Err(not_now("the open request differs from the survey"))
                };
                if let Err(error) = allowed {
                    self.not_opened(Some(D::close_survey(board)));
                    return Err(error.into());
                }
                D::configure(board, request)
            }
            other => {
                self.state = other;
                return Err(not_now("the cameras were opened before").into());
            }
        };
        match opening {
            Ok((cameras, opened)) => {
                let cameras = Arc::new(cameras);
                self.shared.outputs.connect(Arc::clone(&cameras));
                self.state = State::Open(Open {
                    cameras,
                    layout: request.slot_layout(&opened.applied),
                    frame_rate_hz: opened.applied.frame_rate_hz,
                    shortest_quiet: opened.shortest_quiet(),
                    shortest_group_limit: opened.shortest_group_limit(),
                    acquisition: Acquisition::Stopped,
                    restart: Restart::Ready,
                    link_errors: BTreeMap::new(),
                    reading_link_errors: None,
                });
                Ok(opened)
            }
            Err(OpenFailure {
                error,
                released,
                readback,
            }) => {
                self.not_opened(released.map(|report| *report));
                Err(OpenRefusal { error, readback })
            }
        }
    }

    fn opened(&mut self) -> Result<&mut Open<D::Cameras>, CameraError> {
        match &mut self.state {
            State::Open(open) => Ok(open),
            State::Unopened(_) | State::Surveyed { .. } | State::Released(_) => {
                Err(not_now("no camera is open"))
            }
        }
    }

    fn start(
        &mut self,
        id: u64,
        request: StartCapture,
        handover: Option<&Handover>,
    ) -> Result<(), CameraError> {
        let shared = Arc::clone(&self.shared);
        let open = self.opened()?;
        match open.acquisition {
            Acquisition::Stopped => {}
            Acquisition::Captured(_) => return Err(not_now("a capture is running already")),
            Acquisition::Abandoned(_) => {
                return Err(not_now(
                    "acquisition failed to stop after the previous start",
                ));
            }
        }
        let pool = handover
            .and_then(|pool| shared.slots.current(pool))
            .ok_or_else(|| not_now("the recorder sent no image slots"))?;
        if open.layout.as_ref() != Some(pool.layout()) {
            return Err(CameraError::failed(
                "the image slots do not fit the applied settings",
            ));
        }
        let (quiet, limit) = (request.quiet, request.group_limit);
        for (name, time, shortest, periods) in [
            ("a quiet time", quiet, open.shortest_quiet, "one period"),
            (
                "a limit for a group",
                limit,
                open.shortest_group_limit,
                "two periods",
            ),
        ] {
            if time < shortest {
                return Err(CameraError::failed(format_args!(
                    "{name} of {time:?} is too short, exposure, readout and {periods} take \
                     {shortest:?}"
                )));
            }
        }
        let (interval, shortest) = (
            request.pulse_reading_interval,
            PulseReading::SHORTEST_INTERVAL,
        );
        if interval < shortest {
            return Err(CameraError::failed(format_args!(
                "a time of {interval:?} between two readings of the pulses is too short, \
                 {shortest:?} is the shortest"
            )));
        }
        open.restart.wait(&shared)?;
        let started = open.start_capture(&shared, pool, id, request);
        // Only a successful stop preserves permission to retry an unsettled baseline.
        started.map_err(|error| match open.abandon_capture() {
            Ok(())
                if error == CameraError::UnsettledBaseline && shared.alarm.raised().is_some() =>
            {
                not_now("the camera process is ending")
            }
            Ok(()) => error,
            Err(also) => CameraError::failed(format_args!("{error}, and then {also}")),
        })
    }

    fn stop(&mut self, request: StopCapture) -> Result<(u64, CaptureEnd), CameraError> {
        let outputs = Arc::clone(&self.shared.outputs);
        let open = self.opened()?;
        let Acquisition::Captured(capture) = &mut open.acquisition else {
            return Err(not_now("no capture is running"));
        };
        capture.expect_silence();
        let switching = Phase::start();
        let triggers_stopped = untimed(outputs.turn_off(Output::Pulses));
        let off = triggers_stopped.is_ok().then(Instant::now);
        // Software request only. The last electrical edge is not measured.
        switching.end("helper-pulses-off", None, Some(triggers_stopped.is_ok()));
        let counts = Phase::start();
        let LastCounts {
            boundaries,
            lost,
            has_last_counters,
            has_ended,
        } = capture.finish(request.limit, triggers_stopped.is_ok());
        counts.end("helper-final-counts", None, None);
        open.restart.after_stop(off, boundaries.is_none_on_its_way);
        Ok((
            capture.id(),
            CaptureEnd {
                triggers_stopped,
                boundaries,
                lost,
                has_last_counters,
                // It must not stop while a thread can still have an image.
                acquisition_stopped: if has_ended {
                    phases::measure("helper-stop-acquisition", None, || open.stop_acquisition())
                } else {
                    let error = "a call to the cameras did not return in time";
                    Err(CameraError::failed(error))
                },
            },
        ))
    }

    fn return_pool(&self, handover: Option<&Handover>) -> Result<(), CameraError> {
        if let State::Open(Open {
            acquisition: Acquisition::Captured(_),
            ..
        }) = self.state
        {
            return Err(not_now("a capture is running"));
        }
        if let Some(pool) = handover
            && !self.shared.slots.give_back(pool)
        {
            return Err(not_now(
                "the image slots changed before they could be returned",
            ));
        }
        Ok(())
    }

    /// Tries every step, whatever the state is and whichever step fails.
    fn release(&mut self) -> Option<ReleaseReport> {
        let mut open = match mem::replace(&mut self.state, State::Released(None)) {
            State::Unopened(_) => return None,
            State::Surveyed { board, .. } => {
                let report = D::close_survey(board);
                self.shared.outputs.not_opened(Some(&report));
                return Some(report);
            }
            State::Released(report) => return report,
            State::Open(open) => open,
        };
        let outputs = &self.shared.outputs;
        // First, because everything else can take long. A request to close has done this
        // already.
        let _ = self.shared.acknowledgement.send(Command::End);
        let earlier_stop = match &open.acquisition {
            Acquisition::Stopped => Ok(()),
            Acquisition::Abandoned(error) => Err(error.clone()),
            Acquisition::Captured(capture) => {
                capture.expect_silence();
                Ok(())
            }
        };
        let triggers_stopped = untimed(outputs.turn_off(Output::Pulses));
        let release_after = open
            .restart
            .release_after(matches!(open.acquisition, Acquisition::Captured(_)));
        let grounded = untimed(outputs.turn_off(Output::ExportedPulses));
        let acquisition = open.abandon_capture();
        if let Some(thread) = self.acknowledgement.take() {
            let _ = thread.join();
        }
        let acknowledgement_low = untimed(outputs.turn_off(Output::Acknowledgement));
        outputs.disconnect();
        let mut shared = open.cameras;
        // Only a guard of the outputs or a thread that reads something for a capture can
        // still use the cameras. All outputs are off.
        let cameras = loop {
            match Arc::try_unwrap(shared) {
                Ok(cameras) => break cameras,
                Err(still_shared) => {
                    shared = still_shared;
                    thread::sleep(Duration::from_millis(1));
                }
            }
        };
        let released = phases::measure("helper-board-close", None, || cameras.close());
        // Never delay output shutdown or returning the board. The recorder
        // may open another process as soon as it receives a clean release.
        if let Some(until) = release_after
            && triggers_stopped.is_ok()
            && grounded.is_ok()
            && acknowledgement_low.is_ok()
        {
            let pause = Phase::start();
            thread::sleep(until.saturating_duration_since(Instant::now()));
            pause.end("helper-quiet-wait", None, None);
        }
        Some(ReleaseReport {
            triggers_stopped: release_result([
                ("stop triggers", triggers_stopped),
                ("ground trigger output", grounded),
            ]),
            acknowledgement_low,
            released: release_result([
                ("stop after failed start", earlier_stop),
                ("stop on release", acquisition),
                ("close cameras", released),
            ]),
        })
    }
}

impl<C: Cameras> Open<C> {
    /// After an error the pulses are off, or the alarm is raised. The caller ends
    /// the capture then.
    fn start_capture(
        &mut self,
        shared: &Arc<Shared>,
        pool: Arc<CameraPool>,
        id: u64,
        request: StartCapture,
    ) -> Result<(), CameraError> {
        // It would send its commands while the pulses come.
        if let Some(reading) = self.reading_link_errors.take() {
            // A panic has raised the alarm already.
            let _ = reading.join();
        }
        self.cameras.start_acquisition()?;
        let capture = Capture::start(&self.cameras, shared, pool, self.frame_rate_hz, id, request);
        let capture = Box::new(capture.map_err(CameraError::failed)?);
        self.acquisition = Acquisition::Captured(capture);
        let Acquisition::Captured(capture) = &mut self.acquisition else {
            unreachable!("it was assigned just now");
        };
        // This can take long, so it comes before the proof that no image arrives.
        let cameras = self.layout.iter().flat_map(SlotLayout::shapes);
        self.link_errors = cameras
            .map(|(camera, _)| (camera, self.cameras.link_errors(camera)))
            .collect();
        let boundaries =
            phases::measure("helper-baseline", None, || capture.baseline(BASELINE_LIMIT))?;
        shared.check_start()?;
        match shared.outputs.turn_on(Output::Pulses) {
            Ok(_) => {}
            Err(NotOn::Refused(error)) => {
                self.restart = Restart::PulsesUnknown;
                return Err(error);
            }
            Err(NotOn::Failed { failure, off }) => {
                return Err(self.restart.start_failed(failure.error, *off));
            }
        }
        capture.expect_images(&boundaries);
        let waiting = Phase::start();
        // On error turn off pulses first. The outer helper-start reports the failure.
        capture
            .await_first_images()
            .and_then(|has_first_images| {
                let label = if has_first_images {
                    "helper-first-image-wait"
                } else {
                    "helper-first-image-timeout"
                };
                waiting.end(label, None, Some(true));
                capture.announce(CaptureStart {
                    boundaries,
                    has_first_images,
                })
            })
            .map_err(|error| {
                self.restart
                    .start_failed(error, shared.outputs.turn_off(Output::Pulses))
            })
    }

    /// Reads nothing unless the connection `is_silent`.
    fn link_errors_since_start(
        &mut self,
        out: &Outbox,
        is_silent: bool,
    ) -> BTreeMap<CameraName, Result<Vec<LinkErrorRise>, CameraError>> {
        let names = self.link_errors.keys().copied().collect();
        let mut later = if is_silent {
            let give_up = Instant::now() + LINK_ERRORS_LIMIT;
            // A crash of the reading must not take the counts of the stop with it.
            out.flush(Some(LINK_ERRORS_LIMIT));
            let limit = give_up.saturating_duration_since(Instant::now());
            let (counts, reading) = link_errors::read(&self.cameras, names, limit);
            self.reading_link_errors = reading;
            counts
        } else {
            BTreeMap::new()
        };
        let errors = |(&camera, earlier): (&CameraName, &Result<LinkErrorCounts, CameraError>)| {
            let later = later.remove(&camera).unwrap_or_else(|| {
                Err(not_now("pulses or images may still have been on their way"))
            });
            (camera, link_errors::between(earlier.clone(), later))
        };
        self.link_errors.iter().map(errors).collect()
    }

    /// Ends a capture whose counts nobody needs, and the acquisition.
    fn abandon_capture(&mut self) -> Result<(), CameraError> {
        let cleanup = Phase::start();
        if let Acquisition::Captured(mut capture) =
            mem::replace(&mut self.acquisition, Acquisition::Stopped)
        {
            capture.end();
        }
        let stopped = self.cameras.stop_acquisition().inspect_err(|error| {
            self.acquisition = Acquisition::Abandoned(error.clone());
        });
        cleanup.end("helper-abandon-capture", None, Some(stopped.is_ok()));
        stopped
    }

    /// After an error everything stays as it is, so that this can be tried again. No thread
    /// may have an image.
    fn stop_acquisition(&mut self) -> Result<(), CameraError> {
        self.cameras.stop_acquisition()?;
        self.acquisition = Acquisition::Stopped;
        Ok(())
    }
}
