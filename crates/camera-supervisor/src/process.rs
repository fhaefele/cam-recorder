use std::{
    collections::BTreeMap,
    error::Error,
    fmt,
    io::{self, ErrorKind},
    mem,
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TryRecvError, sync_channel},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{
    CameraError, CaptureEnd, CompletedGroup, CounterReport, ExitReason, Frame, FromCameras,
    InputSample, MessageReader, MessageTooLong, MonotonicNanos, OpenRequest, Opened,
    QuietBoundaries, ReadError, ReleaseReport, StartCapture, StopCapture, Switched, ToCameras,
    encode, send_all,
};
use cam_recorder_images::{ImageLease, ImagePool};
use cam_recorder_model::CameraName;

use crate::{Exit, Output, Supervisor, child::Child};

/// Messages that wait for the recorder. With the most frequent ones, this is
/// about three seconds. The camera process keeps as many again.
const WAITING_MESSAGES: usize = 4096;
/// How soon a freed slot is granted if the camera process has none.
const GRANT_INTERVAL: Duration = Duration::from_millis(1);
/// So many fit into one message.
const GRANTS_PER_MESSAGE: usize = 1000;

/// What arrives from the camera process, in the order in which it was sent.
#[derive(Debug)]
pub enum Event {
    Opened(Result<Opened, CameraError>),
    /// The pulses run. Groups can arrive earlier.
    Started(Result<QuietBoundaries, CameraError>),
    /// All groups of the capture have arrived.
    Stopped(Result<CaptureEnd, CameraError>),
    /// All slots without a lease are free. After an error the process keeps the
    /// pool.
    PoolReturned(Result<ImagePool, CameraError>),
    AcknowledgementRaised(Result<Switched, CameraError>),
    AcknowledgementLowered(Result<Switched, CameraError>),
    Group(Group),
    Counters(CounterReport),
    /// The next samples of the front input, oldest first.
    Input(Vec<InputSample>),
    /// The front input was not read in between, so a pulse can have been missed.
    InputPaused {
        from: MonotonicNanos,
        to: MonotonicNanos,
    },
    /// The front input is not read any more.
    InputFailed(CameraError),
    /// No further group arrives until the next start.
    Fault(CameraError),
}

/// One image of each camera in the order of their arrival.
///
/// That they belong to the same Frame Trigger is not proven.
#[derive(Debug)]
pub struct Group {
    /// Has the images of the frames that were delivered.
    pub images: ImageLease,
    /// Has an entry for every camera of the pool.
    pub frames: BTreeMap<CameraName, Frame>,
    pub pulse_count: Option<u64>,
    /// When the camera process had copied the images.
    pub finished: MonotonicNanos,
    /// When the message arrived here.
    pub arrived: MonotonicNanos,
}

/// A request that the camera process has to answer in time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Operation {
    Open,
    TakePool,
    Start,
    /// The next group while pulses come and slots are granted. Nobody asks for it.
    DeliverGroup,
    Stop,
    ReturnPool,
    RaiseAcknowledgement,
    LowerAcknowledgement,
    Close,
}

impl fmt::Display for Operation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Open => "opening the cameras",
            Self::TakePool => "taking the image slots",
            Self::Start => "starting the capture",
            Self::DeliverGroup => "delivering the next images",
            Self::Stop => "stopping the capture",
            Self::ReturnPool => "returning the image slots",
            Self::RaiseAcknowledgement => "raising the acknowledgement",
            Self::LowerAcknowledgement => "lowering the acknowledgement",
            Self::Close => "closing the cameras",
        })
    }
}

/// The camera process is of no use any more. Only
/// [`finish`](CameraProcess::finish) remains.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// It ended or closed the connection. [`End::exit`] says more.
    Ended,
    TimedOut(Operation),
    /// It does not read what the recorder sends.
    NotReading,
    WrongMessage(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ended => f.write_str("the camera process ended unexpectedly"),
            Self::TimedOut(operation) => {
                write!(f, "the camera process did not finish {operation} in time")
            }
            Self::NotReading => f.write_str("the camera process does not read its messages"),
            Self::WrongMessage(text) => {
                write!(f, "the camera process sent a wrong message: {text}")
            }
        }
    }
}

impl Error for Failure {}

/// The request was not sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestError {
    /// An earlier request of this kind has no answer yet.
    NotAnsweredYet(Operation),
    TooLong(MessageTooLong),
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAnsweredYet(operation) => {
                write!(f, "the camera process is still {operation}")
            }
            Self::TooLong(error) => error.fmt(f),
        }
    }
}

impl Error for RequestError {}

/// The pool comes back unchanged.
#[derive(Debug)]
pub struct HandOverRefused {
    pub pool: ImagePool,
    reason: &'static str,
}

impl fmt::Display for HandOverRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason)
    }
}

impl Error for HandOverRefused {}

/// What is known about the Frame Triggers and the acknowledgement output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outputs {
    /// The process did not change them.
    Untouched,
    /// The pulses are stopped and the acknowledgement is low, which was read back.
    Safe,
    /// A cleanup process has been started. [`Supervisor::settle`] has its result.
    Unknown,
}

/// Everything that is left of a camera process.
#[derive(Debug)]
pub struct End {
    /// Why it could not be closed as usual.
    pub failure: Option<Failure>,
    pub exit: Exit,
    pub outputs: Outputs,
    /// What the process itself reported at its end.
    pub release: Option<ReleaseReport>,
    /// What had arrived and was not returned by [`CameraProcess::next`].
    pub events: Vec<Event>,
    /// The pool that the process had, ready for the next one. `None` as well if
    /// the process [still runs](Exit::StillRunning) and can write to it. Leases
    /// stay valid in any case.
    pub pool: Option<ImagePool>,
    pub output: Output,
}

/// A running camera process.
///
/// Requests return at once, and [`Self::next`] returns their answers. Dropping
/// this kills the process.
#[derive(Debug)]
pub struct CameraProcess<'a> {
    supervisor: &'a mut Supervisor,
    /// Present until the end.
    child: Option<Child>,
    socket: UnixStream,
    arrivals: Receiver<Arrival>,
    reader: Option<JoinHandle<()>>,
    /// Present while the process can write to it.
    pool: Option<ImagePool>,
    /// Whether the process gets every free slot of the pool.
    granting: bool,
    deadlines: BTreeMap<Operation, Instant>,
    failure: Option<Failure>,
    open_requested: bool,
    /// How long the next group may take.
    group_limit: Duration,
    /// The last message, once it has arrived.
    closed: Option<Option<ReleaseReport>>,
}

#[derive(Debug)]
struct Arrival {
    at: MonotonicNanos,
    message: Result<FromCameras, String>,
}

impl<'a> CameraProcess<'a> {
    pub(crate) fn new(
        supervisor: &'a mut Supervisor,
        child: Child,
        socket: UnixStream,
    ) -> io::Result<Self> {
        socket.set_read_timeout(None)?;
        socket.set_write_timeout(Some(supervisor.limits.send))?;
        let (sender, arrivals) = sync_channel(WAITING_MESSAGES);
        let source = socket.try_clone()?;
        let reader = thread::Builder::new()
            .name("camera messages".to_owned())
            .spawn(move || read(&source, &sender))?;
        Ok(Self {
            supervisor,
            child: Some(child),
            socket,
            arrivals,
            reader: Some(reader),
            pool: None,
            granting: false,
            deadlines: BTreeMap::new(),
            failure: None,
            open_requested: false,
            group_limit: Duration::MAX,
            closed: None,
        })
    }

    pub fn id(&self) -> u32 {
        self.child.as_ref().map_or(0, Child::id)
    }

    /// Asks for the cameras with these settings. A process does this once, and
    /// [`Event::Opened`] is the answer.
    pub fn open(&mut self, request: OpenRequest) -> Result<(), RequestError> {
        let limit = self.supervisor.limits.open;
        self.request(Operation::Open, limit, ToCameras::Open(request))?;
        self.open_requested = true;
        Ok(())
    }

    /// Lets the process fill the slots of the pool, now and whenever one becomes
    /// free, until the pool is requested back.
    pub fn hand_over(&mut self, pool: ImagePool) -> Result<(), HandOverRefused> {
        let reason = if self.pool.is_some() || self.deadlines.contains_key(&Operation::TakePool) {
            Some("the camera process has image slots already")
        } else if pool.usage().granted > 0 {
            Some("another camera process has slots of this pool")
        } else {
            None
        };
        if let Some(reason) = reason {
            return Err(HandOverRefused { pool, reason });
        }
        let limit = self.supervisor.limits.pool;
        // The conditions of the errors were checked above.
        let _ = self.request(Operation::TakePool, limit, ToCameras::TakePool);
        if self.failure.is_none() {
            match pool.send_to(&self.socket) {
                Ok(()) => self.granting = true,
                Err(error) => self.failure = Some(sending_failed(&error)),
            }
        }
        self.pool = Some(pool);
        self.grant();
        Ok(())
    }

    /// Looks at the pool that the process has.
    pub fn pool(&self) -> Option<&ImagePool> {
        self.pool.as_ref()
    }

    /// Answered by [`Event::Started`].
    pub fn start_capture(&mut self, capture: StartCapture) -> Result<(), RequestError> {
        let quiet = capture.quiet.saturating_mul(2);
        let limit = self.supervisor.limits.start.saturating_add(quiet);
        self.request(Operation::Start, limit, ToCameras::Start(capture))?;
        // Counted anew from the answer on. A stop or a fault can come before it.
        let first_group = after(limit.saturating_add(self.group_limit));
        self.deadlines.insert(Operation::DeliverGroup, first_group);
        Ok(())
    }

    /// Answered by [`Event::Stopped`].
    pub fn stop_capture(&mut self, stop: StopCapture) -> Result<(), RequestError> {
        let own = stop.limit.saturating_add(stop.quiet);
        let limit = self.supervisor.limits.stop.saturating_add(own);
        self.request(Operation::Stop, limit, ToCameras::Stop(stop))?;
        self.deadlines.remove(&Operation::DeliverGroup);
        Ok(())
    }

    /// Asks for the pool while no capture runs. Answered by
    /// [`Event::PoolReturned`].
    pub fn request_pool(&mut self) -> Result<(), RequestError> {
        let limit = self.supervisor.limits.pool;
        self.request(Operation::ReturnPool, limit, ToCameras::ReturnPool)?;
        self.granting = false;
        Ok(())
    }

    /// Raises the acknowledgement for this long. The camera process lowers it by
    /// itself. Answered by [`Event::AcknowledgementRaised`] and
    /// [`Event::AcknowledgementLowered`], and only then can the next one follow.
    pub fn pulse_acknowledgement(&mut self, length: Duration) -> Result<(), RequestError> {
        let lowering = Operation::LowerAcknowledgement;
        if self.deadlines.contains_key(&lowering) {
            return Err(RequestError::NotAnsweredYet(lowering));
        }
        let limit = self.supervisor.limits.acknowledgement;
        let message = ToCameras::PulseAcknowledgement { length };
        self.request(Operation::RaiseAcknowledgement, limit, message)?;
        // Raising may use up its own limit first.
        let lowered = after(length.saturating_add(2 * limit));
        self.deadlines.insert(lowering, lowered);
        Ok(())
    }

    /// Ends the current pulse early, so that its
    /// [`Event::AcknowledgementLowered`] comes sooner. Does nothing without a
    /// pulse.
    pub fn lower_acknowledgement(&mut self) {
        // Raising may use up its own limit first.
        let latest = after(2 * self.supervisor.limits.acknowledgement);
        let Some(lowered) = self.deadlines.get_mut(&Operation::LowerAcknowledgement) else {
            return;
        };
        *lowered = latest.min(*lowered);
        match encode(ToCameras::LowerAcknowledgement) {
            Ok(bytes) => self.send(&bytes),
            Err(error) => self.failure = Some(Failure::WrongMessage(error.to_string())),
        }
    }

    /// What the process has printed so far.
    pub fn output(&self) -> Output {
        self.child.as_ref().map(Child::output).unwrap_or_default()
    }

    /// The next event, or `None` if there is none until then.
    ///
    /// The recorder has to call this all the time, because it also grants the free
    /// slots and notices requests that are not answered in time. After a failure
    /// it returns the same one again.
    pub fn next(&mut self, until: Instant) -> Result<Option<Event>, Failure> {
        while let Some(arrival) = self.receive(until)? {
            if let Some(event) = self.handle(arrival) {
                return Ok(Some(event));
            }
        }
        Ok(None)
    }

    /// Asks the process to close, waits for its end, and kills it if necessary.
    pub fn finish(mut self) -> End {
        self.end(true)
    }

    fn request(
        &mut self,
        operation: Operation,
        limit: Duration,
        message: ToCameras,
    ) -> Result<(), RequestError> {
        if self.deadlines.contains_key(&operation) {
            return Err(RequestError::NotAnsweredYet(operation));
        }
        let bytes = encode(message).map_err(RequestError::TooLong)?;
        self.deadlines.insert(operation, after(limit));
        self.send(&bytes);
        Ok(())
    }

    /// A failure is returned by the next call of [`Self::next`].
    fn send(&mut self, bytes: &[u8]) {
        if self.failure.is_none()
            && let Err(error) = send_all(&self.socket, bytes)
        {
            self.failure = Some(match error.kind() {
                ErrorKind::WouldBlock | ErrorKind::TimedOut => Failure::NotReading,
                _ => Failure::Ended,
            });
        }
    }

    fn grant(&mut self) {
        if self.is_starved() {
            // The process cannot be late with a group for which it has no slot.
            self.expect_group();
        }
        while self.granting
            && self.failure.is_none()
            && let Some(pool) = &self.pool
        {
            let grants = std::iter::from_fn(|| pool.grant());
            let grants: Vec<_> = grants.take(GRANTS_PER_MESSAGE).collect();
            if grants.is_empty() {
                return;
            }
            match encode(ToCameras::Grants(grants)) {
                Ok(bytes) => self.send(&bytes),
                Err(error) => self.failure = Some(Failure::WrongMessage(error.to_string())),
            }
        }
    }

    /// Whether the process waits for slots that the recorder has.
    fn is_starved(&self) -> bool {
        let no_slot = |pool: &ImagePool| pool.usage().granted == 0;
        self.granting && self.pool.as_ref().is_some_and(no_slot)
    }

    /// Begins the time for the next group anew, if there will be one.
    fn expect_group(&mut self) {
        if let Some(at) = self.deadlines.get_mut(&Operation::DeliverGroup) {
            *at = after(self.group_limit);
        }
    }

    /// Waits for the next message, or returns `None` when the time is over.
    fn receive(&mut self, until: Instant) -> Result<Option<Arrival>, Failure> {
        loop {
            self.grant();
            if let Some(failure) = &self.failure {
                return Err(failure.clone());
            }
            let failure = match self.arrivals.try_recv() {
                Ok(arrival) => return Ok(Some(arrival)),
                Err(TryRecvError::Disconnected) => Failure::Ended,
                Err(TryRecvError::Empty) => {
                    let now = Instant::now();
                    let next = self.deadlines.iter().min_by_key(|(_, at)| **at);
                    match next.map(|(&operation, &at)| (operation, at)) {
                        Some((operation, at)) if at <= now => Failure::TimedOut(operation),
                        _ if until <= now => return Ok(None),
                        next => {
                            let mut wake = next.map_or(until, |(_, at)| at.min(until));
                            if self.is_starved() {
                                wake = wake.min(now + GRANT_INTERVAL);
                            }
                            match self.arrivals.recv_timeout(wake - now) {
                                Ok(arrival) => return Ok(Some(arrival)),
                                Err(RecvTimeoutError::Timeout) => continue,
                                Err(RecvTimeoutError::Disconnected) => Failure::Ended,
                            }
                        }
                    }
                }
            };
            self.failure = Some(failure);
        }
    }

    /// Checks a message. Some of them are not for the caller, and a wrong one is a
    /// failure.
    fn handle(&mut self, arrival: Arrival) -> Option<Event> {
        let event = arrival
            .message
            .and_then(|message| self.event(message, arrival.at));
        event.unwrap_or_else(|text| {
            self.failure.get_or_insert(Failure::WrongMessage(text));
            None
        })
    }

    fn event(&mut self, message: FromCameras, at: MonotonicNanos) -> Result<Option<Event>, String> {
        Ok(Some(match message {
            FromCameras::Opened(result) => {
                self.answered(Operation::Open)?;
                if let Ok(opened) = &result {
                    let periods = Duration::try_from_secs_f64(2.0 / opened.applied.frame_rate_hz)
                        .map_err(|_| "the frame rate is not positive")?;
                    self.group_limit = self.supervisor.limits.group.saturating_add(periods);
                }
                Event::Opened(result)
            }
            FromCameras::PoolTaken => {
                self.answered(Operation::TakePool)?;
                return Ok(None);
            }
            FromCameras::Started(result) => {
                self.answered(Operation::Start)?;
                if result.is_ok() {
                    self.expect_group();
                } else {
                    self.deadlines.remove(&Operation::DeliverGroup);
                }
                Event::Started(result)
            }
            FromCameras::Stopped(result) => {
                self.answered(Operation::Stop)?;
                Event::Stopped(result)
            }
            FromCameras::PoolReturned(result) => {
                self.answered(Operation::ReturnPool)?;
                match (result, self.pool.take()) {
                    (Ok(()), Some(pool)) => {
                        pool.reclaim_granted();
                        Event::PoolReturned(Ok(pool))
                    }
                    (Ok(()), None) => {
                        let text = "the camera process has no image slots".to_owned();
                        Event::PoolReturned(Err(CameraError::NotPossibleNow(text)))
                    }
                    (Err(error), pool) => {
                        self.granting = pool.is_some();
                        self.pool = pool;
                        Event::PoolReturned(Err(error))
                    }
                }
            }
            FromCameras::AcknowledgementRaised(result) => {
                self.answered(Operation::RaiseAcknowledgement)?;
                if let Err(CameraError::NotPossibleNow(_)) = result {
                    self.deadlines.remove(&Operation::LowerAcknowledgement);
                }
                Event::AcknowledgementRaised(result)
            }
            FromCameras::AcknowledgementLowered(result) => {
                self.answered(Operation::LowerAcknowledgement)?;
                Event::AcknowledgementLowered(result)
            }
            FromCameras::Closed(report) => {
                // It also comes without a request, if the process has to end.
                self.deadlines.remove(&Operation::Close);
                self.closed = Some(report);
                return Ok(None);
            }
            FromCameras::Group(group) => {
                self.expect_group();
                Event::Group(self.accept(group, at)?)
            }
            FromCameras::Counters(report) => Event::Counters(report),
            FromCameras::Input(samples) => Event::Input(samples),
            FromCameras::InputPaused { from, to } => Event::InputPaused { from, to },
            FromCameras::InputFailed(error) => Event::InputFailed(error),
            FromCameras::Fault(error) => {
                self.deadlines.remove(&Operation::DeliverGroup);
                Event::Fault(error)
            }
            FromCameras::CleanedUp(_) => {
                return Err("a cleanup was reported that nobody asked for".to_owned());
            }
        }))
    }

    fn answered(&mut self, operation: Operation) -> Result<(), String> {
        match self.deadlines.remove(&operation) {
            Some(_) => Ok(()),
            None => Err(format!("an answer to {operation} that nobody asked for")),
        }
    }

    fn accept(&self, group: CompletedGroup, arrived: MonotonicNanos) -> Result<Group, String> {
        let pool = self.pool.as_ref().ok_or("a group without image slots")?;
        let images = pool.accept(group.slot).map_err(|error| error.to_string())?;
        let cameras = pool.layout().shapes().map(|(camera, _)| camera);
        let delivered = group
            .frames
            .iter()
            .filter(|(_, frame)| matches!(frame, Frame::Delivered(_)))
            .map(|(camera, _)| camera);
        if !cameras.eq(group.frames.keys().copied()) || !delivered.eq(images.cameras()) {
            return Err("the images of a group do not fit its frames".to_owned());
        }
        Ok(Group {
            images,
            frames: group.frames,
            pulse_count: group.pulse_count,
            finished: group.finished,
            arrived,
        })
    }

    fn end(&mut self, ask: bool) -> End {
        let limits = self.supervisor.limits.clone();
        let mut events = Vec::new();
        self.granting = false;
        if ask && self.failure.is_none() {
            // Other answers may still arrive, but only this one limits the time.
            let later = Instant::now() + 2 * limits.close;
            self.deadlines.values_mut().for_each(|at| *at = later);
            // Nothing is outstanding, and the message is short.
            let _ = self.request(Operation::Close, limits.close, ToCameras::Close);
            while self.closed.is_none()
                && let Ok(Some(arrival)) = self.receive(later)
            {
                events.extend(self.handle(arrival));
            }
        }
        let Some(mut child) = self.child.take() else {
            unreachable!("the process is ended once");
        };
        let ends_itself = self.closed.is_some() || self.failure == Some(Failure::Ended);
        let mut exit = child.wait(if ends_itself {
            limits.exit
        } else {
            Duration::ZERO
        });
        if exit == Exit::StillRunning {
            exit = child.kill(limits.kill);
        }

        // Everything that was sent can still be read after this. It only ends a
        // connection that somebody else holds open.
        let _ = self.socket.shutdown(Shutdown::Both);
        while let Ok(arrival) = self.arrivals.recv() {
            events.extend(self.handle(arrival));
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }

        let release = self.closed.take();
        let outputs = match &release {
            // Counts more than a report, which can be from before a late call.
            _ if exit == Exit::Reason(ExitReason::OutputsUnknown) => Outputs::Unknown,
            Some(None) => Outputs::Untouched,
            Some(Some(report)) if report.outputs_are_safe() => Outputs::Safe,
            None if !self.open_requested => Outputs::Untouched,
            Some(Some(_)) | None => Outputs::Unknown,
        };
        let given_back = match &release {
            Some(Some(report)) => report.released.is_ok(),
            Some(None) | None => outputs == Outputs::Untouched,
        };
        if !given_back {
            self.supervisor.keep_device();
        }
        let output = child.output();
        let mut pool = self.pool.take();
        if exit == Exit::StillRunning {
            pool = None;
            self.supervisor.stuck = Some(child);
        } else {
            if let Some(pool) = &pool {
                pool.reclaim_granted();
            }
            if outputs == Outputs::Unknown {
                self.supervisor.begin_clean_up();
            }
        }
        End {
            failure: self.failure.clone(),
            exit,
            outputs,
            release: release.flatten(),
            events,
            pool,
            output,
        }
    }
}

impl Drop for CameraProcess<'_> {
    fn drop(&mut self) {
        if self.child.is_some() {
            mem::drop(self.end(false));
        }
    }
}

/// The time after which something is too late. Nobody waits for a time that the
/// clock cannot express, so a day stands for it.
fn after(limit: Duration) -> Instant {
    let now = Instant::now();
    let day = Duration::from_secs(24 * 60 * 60);
    now.checked_add(limit).unwrap_or(now + day)
}

fn sending_failed(error: &cam_recorder_images::SendError) -> Failure {
    match error {
        cam_recorder_images::SendError::Io(error)
            if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
        {
            Failure::NotReading
        }
        _ => Failure::Ended,
    }
}

/// Receives messages as soon as they arrive, so that their time is right and the
/// camera process never waits for the recorder's other work.
fn read(socket: &UnixStream, arrivals: &SyncSender<Arrival>) {
    let mut reader = MessageReader::new();
    loop {
        let message = match reader.read(socket) {
            Ok(Some(message)) => Ok(message),
            // A process that dies can leave a part of a message, or messages that it
            // has not read, which is an error here.
            Ok(None) | Err(ReadError::Io(_) | ReadError::CutOff) => return,
            Err(error) => Err(error.to_string()),
        };
        let at = MonotonicNanos::now();
        let last = message.is_err();
        if arrivals.send(Arrival { at, message }).is_err() || last {
            return;
        }
    }
}
