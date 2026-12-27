use std::{
    collections::BTreeMap,
    error::Error,
    fmt,
    io::{self, ErrorKind},
    mem,
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{
    CameraError, CaptureEnd, CaptureFault, CompletedGroup, CounterReport, ExitReason, Frame,
    FromCameras, InputSample, MessageReader, MessageTooLong, MonotonicNanos, OpenRequest, Opened,
    PulseReading, QuietBoundaries, ReadError, ReleaseReport, StartCapture, StopCapture, Switched,
    ToCameras, encode, send_all,
};
use cam_recorder_images::{ImageLease, ImagePool, SendError};
use cam_recorder_model::CameraName;

use crate::{
    Exit, Output, Supervisor,
    child::Child,
    connection::Connection,
    expectations::{Expectations, LONGEST_WAIT},
    inbox::{Nothing, Receiver, Sender, inbox},
};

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
    Stopped(Result<Box<CaptureEnd>, CameraError>),
    /// All slots without a lease are free. After an error the process keeps the
    /// pool.
    PoolReturned(Result<ImagePool, CameraError>),
    AcknowledgementRaised(Result<Switched, CameraError>),
    AcknowledgementLowered(Result<Switched, CameraError>),
    Group(Group),
    Counters(CounterReport),
    Pulses(PulseReading),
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
    Fault(CaptureFault),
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
    /// When the camera process had copied the images.
    pub finished: MonotonicNanos,
    /// When the message arrived here, or later if the recorder was busy for more
    /// than a second.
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
    /// The process has no image slots.
    NoPool,
    TooLong(MessageTooLong),
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAnsweredYet(operation) => {
                write!(f, "the camera process is still {operation}")
            }
            Self::NoPool => f.write_str("the camera process has no image slots"),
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
    /// A cleanup process has been started, or will be once this process has ended.
    /// [`Supervisor::settle`] has its result.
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
    connection: Arc<Connection>,
    arrivals: Receiver<Arrival>,
    reader: Option<JoinHandle<()>>,
    /// Closing the channel ends the thread.
    life: Option<(mpsc::Sender<()>, JoinHandle<()>)>,
    /// Present while the process can write to it.
    pool: Option<ImagePool>,
    /// Whether [`Self::end`] was called.
    is_ending: bool,
    expected: Expectations,
    failure: Option<Failure>,
    open_requested: bool,
    /// The times of the capture that runs, and of the one that was requested last.
    running: CaptureTimes,
    requested: CaptureTimes,
    /// The last message, once it has arrived.
    closed: Option<Option<ReleaseReport>>,
}

/// The times that a request to start a capture contains.
#[derive(Clone, Copy, Debug, Default)]
struct CaptureTimes {
    /// For the first image of a group, and then for the others.
    group: Duration,
    /// Between the readings of the counts.
    quiet: Duration,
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
        let connection = Arc::new(Connection::new(socket));
        // An error drops the channels, which ends the threads. The one that reads also
        // needs the end of the process, which follows.
        let (life, ended) = mpsc::channel();
        let shown = Arc::clone(&connection);
        let showing = thread::Builder::new()
            .name("sign of life".to_owned())
            .spawn(move || shown.show_life(&ended))?;
        let (sender, arrivals) = inbox();
        let source = Arc::clone(&connection);
        let reader = thread::Builder::new()
            .name("camera messages".to_owned())
            .spawn(move || read(&source, &sender))?;
        Ok(Self {
            supervisor,
            child: Some(child),
            connection,
            arrivals,
            reader: Some(reader),
            life: Some((life, showing)),
            pool: None,
            is_ending: false,
            expected: Expectations::new(Instant::now()),
            failure: None,
            open_requested: false,
            running: CaptureTimes::default(),
            requested: CaptureTimes::default(),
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

    /// Lets the process fill the slots of the pool until it is requested back.
    /// [`Self::start_capture`] and [`Self::next`] grant those that are free.
    pub fn hand_over(&mut self, pool: ImagePool) -> Result<(), HandOverRefused> {
        let reason = if self.pool.is_some() {
            Some("the camera process has image slots already")
        } else if pool.usage().granted > 0 {
            Some("another camera process has slots of this pool")
        } else {
            None
        };
        if let Some(reason) = reason {
            return Err(HandOverRefused { pool, reason });
        }
        self.expect(Operation::TakePool, self.supervisor.limits.pool);
        self.write(|socket| {
            let take = encode(ToCameras::TakePool).map_err(io::Error::other)?;
            send_all(socket, &take)?;
            pool.send_to(socket)
        });
        self.pool = Some(pool);
        Ok(())
    }

    /// Looks at the pool that the process has.
    pub fn pool(&self) -> Option<&ImagePool> {
        self.pool.as_ref()
    }

    /// Answered by [`Event::Started`]. The process has the free slots before the
    /// first pulse, even if [`Self::next`] is called only later. The images of the
    /// pulses are lost while leases hold all slots. An earlier start, a stop or a request
    /// for the pool must have its answer.
    pub fn start_capture(&mut self, capture: StartCapture) -> Result<(), RequestError> {
        if self.pool.is_none() {
            return Err(RequestError::NoPool);
        }
        // Before anything is sent. A pool that was asked back gets no more slots. A
        // fault of the capture that is being stopped can still arrive, and it would
        // count for the new one.
        for operation in [Operation::Start, Operation::ReturnPool, Operation::Stop] {
            if self.expected.has(operation) {
                return Err(RequestError::NotAnsweredYet(operation));
            }
        }
        // The process reads this before the start. It may still be taking the pool
        // and read nothing, so more than one message could hold up the recorder.
        self.grant_some();
        let quiet = capture.quiet.saturating_mul(2);
        let limits = &self.supervisor.limits;
        // They start one after the other.
        let cameras = self.pool().map_or(0, |pool| pool.layout().shapes().count());
        let cameras = limits.start_camera.saturating_mul(cameras as u32);
        let limit = limits.start.saturating_add(cameras).saturating_add(quiet);
        let requested = CaptureTimes {
            group: capture.group_limit,
            quiet: capture.quiet,
        };
        // Before the first message of the capture can arrive.
        self.arrivals.set_capturing(true);
        self.request(Operation::Start, limit, ToCameras::Start(capture))?;
        self.requested = requested;
        Ok(())
    }

    /// Answered by [`Event::Stopped`].
    pub fn stop_capture(&mut self, stop: StopCapture) -> Result<(), RequestError> {
        // The last pair of readings can begin at the end of the limit.
        // The answer to the last start can still be on its way.
        let quiet = self.running.quiet.max(self.requested.quiet);
        let own = stop.limit.saturating_add(quiet);
        let limit = self.supervisor.limits.stop.saturating_add(own);
        self.request(Operation::Stop, limit, ToCameras::Stop(stop))?;
        self.arrivals.set_capturing(false);
        self.expected.end(Operation::DeliverGroup);
        Ok(())
    }

    /// Asks for the pool while no capture runs. Answered by
    /// [`Event::PoolReturned`].
    pub fn request_pool(&mut self) -> Result<(), RequestError> {
        if self.pool.is_none() {
            return Err(RequestError::NoPool);
        }
        let limit = self.supervisor.limits.pool;
        self.request(Operation::ReturnPool, limit, ToCameras::ReturnPool)
    }

    /// Raises the acknowledgement for this long. The camera process lowers it by
    /// itself. Answered by [`Event::AcknowledgementRaised`] and
    /// [`Event::AcknowledgementLowered`], and only then can the next one follow.
    pub fn pulse_acknowledgement(&mut self, length: Duration) -> Result<(), RequestError> {
        let lowering = Operation::LowerAcknowledgement;
        if self.expected.has(lowering) {
            return Err(RequestError::NotAnsweredYet(lowering));
        }
        let limit = self.supervisor.limits.acknowledgement;
        let message = ToCameras::PulseAcknowledgement { length };
        self.request(Operation::RaiseAcknowledgement, limit, message)?;
        self.expect(lowering, length.saturating_add(limit));
        Ok(())
    }

    /// Ends the current pulse early, so that its
    /// [`Event::AcknowledgementLowered`] comes sooner. Does nothing without a
    /// pulse.
    pub fn lower_acknowledgement(&mut self) {
        let lowering = Operation::LowerAcknowledgement;
        if !self.expected.has(lowering) {
            return;
        }
        let limit = self.supervisor.limits.acknowledgement;
        self.expected.ask_again(lowering, limit, Instant::now());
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
    /// The recorder has to call this all the time, at least twice per second. It also
    /// grants the free slots, and it notices requests that are not answered in time.
    /// From a start to a fault or the request to stop, the process ends itself if nobody calls
    /// this for about 11 s. At any other time the recorder may be busy for longer.
    /// Time in which the recorder is slower than that does not count for the process.
    /// After a failure this returns the same one again.
    pub fn next(&mut self, until: Instant) -> Result<Option<Event>, Failure> {
        while let Some(arrival) = self.receive(until)? {
            if let Some(event) = self.handle(arrival) {
                return Ok(Some(event));
            }
        }
        Ok(None)
    }

    /// Asks the process to close, waits for its end, and kills it if necessary.
    ///
    /// The process first does what it was asked before, for which the usual limits
    /// go on. While the cameras are being opened this can take long.
    ///
    /// The groups that arrive meanwhile keep their slots, so images are lost if more
    /// of them wait than slots are free. Without a request to stop, only the counters of
    /// the board show them, because no [`CaptureEnd`] comes. Whoever needs all images or
    /// their counts calls [`Self::next`] until [`Event::Stopped`] first.
    pub fn finish(mut self) -> End {
        self.end(true)
    }

    fn request(
        &mut self,
        operation: Operation,
        limit: Duration,
        message: ToCameras,
    ) -> Result<(), RequestError> {
        if self.expected.has(operation) {
            return Err(RequestError::NotAnsweredYet(operation));
        }
        let bytes = encode(message).map_err(RequestError::TooLong)?;
        self.expect(operation, limit);
        self.send(&bytes);
        Ok(())
    }

    fn expect(&mut self, operation: Operation, limit: Duration) {
        self.expected.expect(operation, limit, Instant::now());
    }

    /// A failure is returned by the next call of [`Self::next`].
    fn send(&mut self, bytes: &[u8]) {
        self.write(|socket| Ok(send_all(socket, bytes)?));
    }

    fn write(&mut self, message: impl FnOnce(&UnixStream) -> Result<(), SendError>) {
        if self.failure.is_none()
            && let Err(error) = self.connection.write(message)
        {
            self.failure = Some(sending_failed(&error));
        }
    }

    fn grant(&mut self) {
        if self.is_starved() {
            // The process cannot be late with a group for which it has no slot.
            self.expect_next_group();
        }
        while self.expected.want_slots(self.is_ending) && self.grant_some() {}
    }

    /// Grants as many free slots as fit into one message. Returns whether there were
    /// any.
    fn grant_some(&mut self) -> bool {
        let Some(pool) = &self.pool else {
            return false;
        };
        if self.failure.is_some() {
            return false;
        }
        let grants = std::iter::from_fn(|| pool.grant());
        let grants: Vec<_> = grants.take(GRANTS_PER_MESSAGE).collect();
        if grants.is_empty() {
            return false;
        }
        match encode(ToCameras::Grants(grants)) {
            Ok(bytes) => self.send(&bytes),
            Err(error) => self.failure = Some(Failure::WrongMessage(error.to_string())),
        }
        true
    }

    /// Whether the process waits for slots that the recorder has.
    fn is_starved(&self) -> bool {
        let no_slot = |pool: &ImagePool| pool.usage().granted == 0;
        self.expected.want_slots(self.is_ending) && self.pool.as_ref().is_some_and(no_slot)
    }

    /// Begins the time for the next group anew, if one is expected.
    fn expect_next_group(&mut self) {
        if self.expected.has(Operation::DeliverGroup) {
            self.expect(Operation::DeliverGroup, self.group_limit());
        }
    }

    /// How long the next group of the running capture may take.
    fn group_limit(&self) -> Duration {
        // The process itself waits so long for the first image of a group, and once
        // more for the others. Then it reports a fault.
        let own = self.running.group.saturating_mul(2);
        own.saturating_add(self.supervisor.limits.group)
    }

    /// Waits for the next message, or returns `None` when the time is over.
    fn receive(&mut self, until: Instant) -> Result<Option<Arrival>, Failure> {
        loop {
            self.grant();
            if let Some(failure) = &self.failure {
                return Err(failure.clone());
            }
            let next = self.expected.next();
            let mut wait = next.map_or(LONGEST_WAIT, |(_, left)| left.min(LONGEST_WAIT));
            if self.is_starved() {
                wait = wait.min(GRANT_INTERVAL);
            }
            let arrival = self.arrivals.receive(until.min(Instant::now() + wait));
            let age = match &arrival {
                Ok(arrival) => MonotonicNanos::now().since(arrival.at),
                Err(_) => Duration::ZERO,
            };
            self.expected.look(age, Instant::now());
            match arrival {
                Ok(arrival) => return Ok(Some(arrival)),
                Err(Nothing::More) => self.failure = Some(Failure::Ended),
                Err(Nothing::Yet) => {
                    if let Some((operation, Duration::ZERO)) = self.expected.next() {
                        self.failure = Some(Failure::TimedOut(operation));
                    } else if until <= Instant::now() {
                        return Ok(None);
                    }
                }
            }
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
                Event::Opened(result)
            }
            FromCameras::PoolTaken => {
                self.answered(Operation::TakePool)?;
                return Ok(None);
            }
            FromCameras::Started(result) => {
                self.answered(Operation::Start)?;
                // An error can also mean that an earlier capture goes on.
                let is_ending = [Operation::Stop, Operation::Close]
                    .iter()
                    .any(|&operation| self.expected.has(operation));
                if result.is_ok() && !is_ending {
                    self.running = self.requested;
                    self.expect(Operation::DeliverGroup, self.group_limit());
                }
                Event::Started(result)
            }
            FromCameras::Stopped(result) => {
                self.answered(Operation::Stop)?;
                Event::Stopped(result.map(Box::new))
            }
            FromCameras::PoolReturned(result) => {
                self.answered(Operation::ReturnPool)?;
                // It was there when it was requested, and nothing else takes it.
                let pool = self.pool.take().ok_or("image slots that it did not have")?;
                match result {
                    Ok(()) => {
                        pool.reclaim_granted();
                        Event::PoolReturned(Ok(pool))
                    }
                    Err(error) => {
                        self.pool = Some(pool);
                        Event::PoolReturned(Err(error))
                    }
                }
            }
            FromCameras::AcknowledgementRaised(result) => {
                self.answered(Operation::RaiseAcknowledgement)?;
                if let Err(CameraError::NotPossibleNow(_)) = result {
                    self.expected.end(Operation::LowerAcknowledgement);
                }
                Event::AcknowledgementRaised(result)
            }
            FromCameras::AcknowledgementLowered(result) => {
                self.answered(Operation::LowerAcknowledgement)?;
                Event::AcknowledgementLowered(result)
            }
            FromCameras::Closed(report) => {
                // It also comes without a request, if the process has to end.
                self.expected.end(Operation::Close);
                self.closed = Some(report);
                return Ok(None);
            }
            FromCameras::Group(group) => {
                self.expect_next_group();
                Event::Group(self.accept(group, at)?)
            }
            FromCameras::Counters(report) => Event::Counters(report),
            FromCameras::Pulses(reading) => Event::Pulses(reading),
            FromCameras::Input(samples) => Event::Input(samples),
            FromCameras::InputPaused { from, to } => Event::InputPaused { from, to },
            FromCameras::InputFailed(error) => Event::InputFailed(error),
            FromCameras::Fault(fault) => {
                self.expected.end(Operation::DeliverGroup);
                Event::Fault(fault)
            }
            FromCameras::CleanedUp(_) => {
                return Err("a cleanup was reported that nobody asked for".to_owned());
            }
            FromCameras::Found(_) => {
                return Err("cameras were reported that nobody asked for".to_owned());
            }
        }))
    }

    fn answered(&mut self, operation: Operation) -> Result<(), String> {
        if self.expected.end(operation) {
            Ok(())
        } else {
            Err(format!("an answer to {operation} that nobody asked for"))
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
            finished: group.finished,
            arrived,
        })
    }

    fn end(&mut self, ask: bool) -> End {
        let limits = self.supervisor.limits.clone();
        let mut events = Vec::new();
        self.is_ending = true;
        if ask && self.failure.is_none() {
            self.expected.end(Operation::DeliverGroup);
            self.arrivals.set_capturing(false);
            // Nothing of this kind is outstanding, and the message is short.
            let _ = self.request(Operation::Close, limits.close, ToCameras::Close);
            // The requests limit the time.
            while self.closed.is_none()
                && let Ok(Some(arrival)) = self.receive(after(Duration::MAX))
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
        let _ = self.connection.socket().shutdown(Shutdown::Both);
        while let Ok(arrival) = self.arrivals.receive(after(Duration::MAX)) {
            events.extend(self.handle(arrival));
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if let Some((life, showing)) = self.life.take() {
            mem::drop(life);
            let _ = showing.join();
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
        if outputs != Outputs::Untouched {
            // The outputs are no longer as an earlier cleanup left them.
            self.supervisor.last_clean_up = None;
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

fn sending_failed(error: &SendError) -> Failure {
    match error {
        SendError::Io(error)
            if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
        {
            Failure::NotReading
        }
        _ => Failure::Ended,
    }
}

/// Receives messages as soon as they arrive, so that their time is right. It only
/// stops while the recorder has not taken one of a capture for about a second.
fn read(connection: &Connection, arrivals: &Sender<Arrival>) {
    let mut reader = MessageReader::new();
    loop {
        let message = match reader.read(connection.socket()) {
            Ok(Some(message)) => {
                connection.count_message();
                if ends_capture(&message) {
                    arrivals.capture_has_ended();
                }
                Ok(message)
            }
            // A process that dies can leave a part of a message, or messages that it
            // has not read, which is an error here.
            Ok(None) | Err(ReadError::Io(_) | ReadError::CutOff) => return,
            Err(error) => Err(error.to_string()),
        };
        let at = MonotonicNanos::now();
        let last = message.is_err();
        if !arrivals.send(Arrival { at, message }) || last {
            return;
        }
    }
}

/// Whether the process takes no more images until the next start. A start that it did
/// not try changes nothing.
const fn ends_capture(message: &FromCameras) -> bool {
    match message {
        FromCameras::Fault(_) => true,
        FromCameras::Started(Err(error)) => !matches!(error, CameraError::NotPossibleNow(_)),
        _ => false,
    }
}
