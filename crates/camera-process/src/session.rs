use std::{
    mem,
    os::unix::net::UnixStream,
    sync::{
        Arc, Mutex, PoisonError,
        mpsc::{Receiver, Sender, channel},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use cam_recorder_camera_protocol::{
    CameraError, CaptureEnd, ExitReason, FromCameras, MessageReader, OpenRequest, Opened,
    QuietBoundaries, ReadError, ReleaseReport, StartCapture, StopCapture, ToCameras,
};
use cam_recorder_images::{CameraPool, SlotLayout};

use crate::{
    CameraDriver, Cameras,
    acknowledgement::{self, Command},
    alarm::{Alarm, SafeOutputs, exit},
    capture::Capture,
    hardware::Hardware,
    outbox::Outbox,
    slots::Slots,
    spawn,
};

/// How long the last messages may take to reach the system.
const FLUSH_LIMIT: Duration = Duration::from_secs(1);
/// How long images may still arrive before the pulses of a capture start.
const BASELINE_LIMIT: Duration = Duration::from_secs(1);

/// What the main thread does, in the order it was asked.
#[derive(Debug)]
pub enum Work {
    Open(OpenRequest),
    Start(StartCapture),
    Stop(StopCapture),
    ReturnPool,
    Close,
    /// The alarm was raised.
    End,
}

/// What several threads use.
#[derive(Debug)]
pub struct Shared {
    pub alarm: Arc<Alarm>,
    pub out: Outbox,
    pub slots: Slots,
    /// Present while the cameras are open.
    acknowledgement: Mutex<Option<Sender<Command>>>,
}

impl Shared {
    pub fn new(alarm: Arc<Alarm>, out: Outbox) -> Self {
        Self {
            alarm,
            out,
            slots: Slots::default(),
            acknowledgement: Mutex::default(),
        }
    }

    fn set_acknowledgement(&self, commands: Option<Sender<Command>>) {
        *self
            .acknowledgement
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = commands;
    }

    fn acknowledge(&self, command: Command) {
        let answer = match command {
            Command::Pulse(_) => FromCameras::AcknowledgementRaised,
            Command::Lower => FromCameras::AcknowledgementLowered,
        };
        let commands = self
            .acknowledgement
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let sent = commands
            .as_ref()
            .is_some_and(|commands| commands.send(command).is_ok());
        if !sent {
            self.out.send(answer(Err(not_now("no camera is open"))));
        }
    }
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
    let wrong = |text: &dyn std::fmt::Display| {
        shared.alarm.raise_with(ExitReason::WrongMessage, text);
    };
    loop {
        let request = match reader.read(socket) {
            Ok(Some(ToCameras::Open(request))) => Work::Open(request),
            Ok(Some(ToCameras::Start(request))) => Work::Start(request),
            Ok(Some(ToCameras::Stop(request))) => Work::Stop(request),
            Ok(Some(ToCameras::ReturnPool)) => Work::ReturnPool,
            Ok(Some(ToCameras::Close)) => Work::Close,
            Ok(Some(ToCameras::PulseAcknowledgement { length })) => {
                shared.acknowledge(Command::Pulse(length));
                continue;
            }
            Ok(Some(ToCameras::LowerAcknowledgement)) => {
                shared.acknowledge(Command::Lower);
                continue;
            }
            Ok(Some(ToCameras::Grants(grants))) => {
                if let Err(error) = shared.slots.add(grants) {
                    return wrong(&error);
                }
                continue;
            }
            Ok(Some(ToCameras::TakePool)) => {
                if shared.slots.current().is_some() {
                    return wrong(&"image slots arrived before the previous ones were returned");
                }
                match CameraPool::receive_from(socket) {
                    Ok(pool) => shared.slots.set(pool),
                    Err(error) => return wrong(&error),
                }
                shared.out.send(FromCameras::PoolTaken);
                continue;
            }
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
    state: State<D>,
}

enum State<D: CameraDriver> {
    Unopened(D),
    Open(Open<D::Cameras>),
    /// Contains what is known about the outputs.
    Released(Option<ReleaseReport>),
}

struct Open<C: Cameras> {
    hardware: Arc<Hardware<C>>,
    /// What the applied settings need.
    layout: Option<SlotLayout>,
    acknowledgement: JoinHandle<()>,
    capture: Option<Capture<C>>,
}

impl<D: CameraDriver> Session<D> {
    pub fn new(driver: D, shared: Arc<Shared>) -> Self {
        Self {
            shared,
            state: State::Unopened(driver),
        }
    }

    /// Does all work and ends the process.
    pub fn run(mut self, work: &Receiver<Work>) -> ! {
        let mut closing = false;
        while !closing
            && self.shared.alarm.raised().is_none()
            && let Ok(work) = work.recv()
        {
            let answer = match work {
                Work::Open(request) => FromCameras::Opened(self.open(&request)),
                Work::Start(request) => FromCameras::Started(self.start(request)),
                Work::Stop(request) => FromCameras::Stopped(self.stop(request)),
                Work::ReturnPool => FromCameras::PoolReturned(self.return_pool()),
                Work::Close | Work::End => {
                    closing = true;
                    continue;
                }
            };
            self.shared.out.send(answer);
        }
        let report = self.release();
        self.shared.out.send(FromCameras::Closed(report));
        if self.shared.alarm.raised() != Some(ExitReason::RecorderGone) {
            self.shared.out.flush(FLUSH_LIMIT);
        }
        exit(self.shared.alarm.raised().unwrap_or(ExitReason::Finished))
    }

    fn open(&mut self, request: &OpenRequest) -> Result<Opened, CameraError> {
        let driver = match mem::replace(&mut self.state, State::Released(None)) {
            State::Unopened(driver) => driver,
            other => {
                self.state = other;
                return Err(not_now("the cameras were opened before"));
            }
        };
        let (cameras, opened) = driver.open(request).map_err(|failure| {
            self.state = State::Released(failure.released.map(|report| *report));
            failure.error
        })?;
        let hardware = Arc::new(Hardware::new(cameras));
        let outputs: Arc<dyn SafeOutputs> = hardware.clone();
        self.shared.alarm.protect(Arc::downgrade(&outputs));

        let (commands, received) = channel();
        let acknowledgement = {
            let (hardware, out) = (Arc::clone(&hardware), self.shared.out.clone());
            // Without this thread nothing works. The panic makes the outputs safe.
            spawn("acknowledgement", move || {
                acknowledgement::serve(&hardware, &received, &out);
            })
            .expect("the system has a thread for the acknowledgement")
        };
        self.shared.set_acknowledgement(Some(commands));
        self.state = State::Open(Open {
            hardware,
            layout: request.slot_layout(&opened.applied),
            acknowledgement,
            capture: None,
        });
        Ok(opened)
    }

    fn opened(&mut self) -> Result<&mut Open<D::Cameras>, CameraError> {
        match &mut self.state {
            State::Open(open) => Ok(open),
            State::Unopened(_) | State::Released(_) => Err(not_now("no camera is open")),
        }
    }

    fn start(&mut self, request: StartCapture) -> Result<QuietBoundaries, CameraError> {
        let shared = Arc::clone(&self.shared);
        let open = self.opened()?;
        if open.capture.is_some() {
            return Err(not_now("a capture is running already"));
        }
        let pool = shared
            .slots
            .current()
            .ok_or_else(|| not_now("the recorder sent no image slots"))?;
        if open.layout.as_ref() != Some(pool.layout()) {
            return Err(CameraError::failed(
                "the image slots do not fit the applied settings",
            ));
        }
        let started = open
            .hardware
            .cameras
            .start_acquisition()
            .and_then(|()| {
                let capture = Capture::start(&open.hardware, &shared, pool, request);
                let capture = open.capture.insert(capture.map_err(CameraError::failed)?);
                capture.boundaries(request.quiet, BASELINE_LIMIT.max(2 * request.quiet))
            })
            .and_then(|boundaries| {
                if !boundaries.settled() {
                    return Err(CameraError::failed(
                        "images or pulses arrive although the generator is stopped",
                    ));
                }
                open.hardware.start_triggers()?;
                Ok(boundaries)
            });
        if started.is_err() {
            // The first error is the one to report. Closing tries this again.
            let _ = open.hardware.cameras.stop_triggers();
            let _ = open.end_capture();
        }
        started
    }

    fn stop(&mut self, request: StopCapture) -> Result<CaptureEnd, CameraError> {
        let open = self.opened()?;
        let Some(capture) = &open.capture else {
            return Err(not_now("no capture is running"));
        };
        let cameras = &open.hardware.cameras;
        let stopped = cameras.stop_triggers();
        let boundaries = capture.boundaries(request.quiet, request.limit);
        let layout = open.layout.iter().flat_map(SlotLayout::shapes);
        let lost = layout
            .map(|(camera, _)| Ok((camera, cameras.lost_images(camera)?)))
            .collect::<Result<_, CameraError>>();
        let ended = open.end_capture();
        stopped?;
        ended?;
        Ok(CaptureEnd {
            boundaries: boundaries?,
            lost: lost?,
        })
    }

    fn return_pool(&mut self) -> Result<(), CameraError> {
        if let State::Open(Open {
            capture: Some(_), ..
        }) = self.state
        {
            return Err(not_now("a capture is running"));
        }
        self.shared.slots.give_back();
        Ok(())
    }

    /// Tries every step, whatever the state is and whichever step fails.
    fn release(&mut self) -> Option<ReleaseReport> {
        let mut open = match mem::replace(&mut self.state, State::Released(None)) {
            State::Unopened(_) => return None,
            State::Released(report) => return report,
            State::Open(open) => open,
        };
        let triggers_stopped = open.hardware.cameras.stop_triggers();
        let acquisition = open.end_capture();
        // Ends its thread, which can still raise the output until then.
        self.shared.set_acknowledgement(None);
        let _ = open.acknowledgement.join();
        let acknowledgement_low = open.hardware.acknowledge(false).map(drop);
        let mut hardware = open.hardware;
        // Only a thread that the alarm has started can still use the cameras. If it
        // hangs, the alarm ends the process.
        let cameras = loop {
            match Arc::try_unwrap(hardware) {
                Ok(hardware) => break hardware.cameras,
                Err(shared) => {
                    hardware = shared;
                    thread::sleep(Duration::from_millis(1));
                }
            }
        };
        let released = cameras.close();
        Some(ReleaseReport {
            triggers_stopped,
            acknowledgement_low,
            released: acquisition.and(released),
        })
    }
}

impl<C: Cameras> Open<C> {
    /// Ends the threads of a capture and then the acquisition.
    fn end_capture(&mut self) -> Result<(), CameraError> {
        if let Some(capture) = self.capture.take() {
            capture.end();
        }
        self.hardware.cameras.stop_acquisition()
    }
}
