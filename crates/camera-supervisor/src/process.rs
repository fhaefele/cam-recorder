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
    CameraError, CaptureEnd, CaptureFault, CaptureStart, CompletedGroup, CounterReport, ExitReason,
    Frame, FromCameras, InputSample, Inventory, LinkErrorRise, MessageReader, MessageTooLong,
    MonotonicNanos, OpenRefusal, OpenRequest, Opened, PulseReading, ReadError, ReleaseReport,
    StartCapture, StopCapture, SwitchError, Switched, ToCameras, encode, send_all,
};
use cam_recorder_images::{ImageLease, ImagePool, SendError, phases::Phase};
use cam_recorder_model::CameraName;

use crate::{
    Exit, Output, Supervisor,
    child::Child,
    connection::Connection,
    expectations::Expectations,
    inbox::{Arrival, Nothing, Receiver, Sender, inbox},
};

/// How soon a freed slot is granted if the camera process has none.
const GRANT_INTERVAL: Duration = Duration::from_millis(1);
/// So many fit into one message.
const GRANTS_PER_MESSAGE: usize = 1000;
/// How many of these messages a start sends at most. All of them have to fit into the
/// socket, because the process may still be taking the pool and read nothing.
const MESSAGES_AT_A_START: usize = 3;
/// How often the time of the requests is looked at.
const LONGEST_WAIT: Duration = Duration::from_millis(100);

/// What arrives from the camera process, in the order in which it was sent.
#[derive(Debug)]
pub enum Event {
    Opened(Result<Opened, CameraError>),
    /// The pulses run. Groups can arrive earlier.
    Started(Result<CaptureStart, CameraError>),
    /// All groups of the capture have arrived.
    Stopped(Result<Box<CaptureEnd>, CameraError>),
    /// All slots without a lease are free. After an error the process keeps the
    /// pool.
    PoolReturned(Result<ImagePool, CameraError>),
    AcknowledgementRaised(Result<Switched, SwitchError>),
    AcknowledgementLowered(Result<Switched, SwitchError>),
    Group(Group),
    /// A group waited for an image slot. See [`FromCameras::SlotWait`].
    SlotWait,
    /// The answer to [`CameraProcess::find_boundary`] with this number.
    BoundaryFound {
        request: u64,
    },
    Counters(CounterReport),
    Pulses(PulseReading),
    /// See [`FromCameras::LinkErrors`].
    LinkErrors(BTreeMap<CameraName, Result<Vec<LinkErrorRise>, CameraError>>),
    /// The next samples of the front input, oldest first.
    Input(Vec<InputSample>),
    /// The front input was not read for so long that a signal can have been missed. The camera
    /// process leaves out pauses of a few milliseconds, although a very short signal can be
    /// missed in one.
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
    /// Host time the camera process spent obtaining the slot.
    pub slot_ns: u64,
    /// Host time the camera process spent copying this group.
    pub copy_ns: u64,
    /// When the camera process had copied the images.
    pub finished: MonotonicNanos,
    /// When the message arrived here, also if the recorder has taken it later.
    pub arrived: MonotonicNanos,
}

/// A request that the camera process has to answer in time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Operation {
    Survey,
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
            Self::Survey => "surveying the cameras",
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
    /// The independent holder of the locked device is gone.
    KeeperLost,
    WrongMessage(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ended => f.write_str("the camera process ended unexpectedly"),
            Self::TimedOut(operation) => {
                write!(f, "the camera process did not finish {operation} in time")
            }
            Self::KeeperLost => f.write_str("the device keeper ended unexpectedly"),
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
    /// This process was asked for its cameras before.
    AskedBefore,
    /// Opening a surveyed connection requires the same camera and board settings.
    DifferentRequest,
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
            Self::AskedBefore => f.write_str("the camera process opens its cameras only once"),
            Self::DifferentRequest => f.write_str("the camera request differs from the survey"),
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

/// Identifies one launch even after the operating system reuses its PID.
#[derive(Clone, Debug, Default)]
pub struct LaunchId(Arc<()>);

impl PartialEq for LaunchId {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for LaunchId {}

/// Everything that is left of a camera process.
#[derive(Debug)]
pub struct End {
    /// The process that returned this evidence.
    pub launch: LaunchId,
    /// Why it could not be closed as usual.
    pub failure: Option<Failure>,
    pub exit: Exit,
    pub outputs: Outputs,
    /// What the process itself reported at its end, unless it has contradicted that or sent
    /// anything else that was wrong.
    pub release: Option<ReleaseReport>,
    /// What had arrived and was not returned by [`CameraProcess::next`].
    pub events: Vec<Event>,
    /// The pool that the process had, ready for the next one. `None` as well if
    /// the process [still runs](Exit::StillRunning) and can write to it. Leases
    /// stay valid in any case. [`CameraProcess::finish_retiring_pool`] can
    /// already have disposed of an unused pool.
    pub pool: Option<ImagePool>,
    pub output: Output,
}

#[derive(Debug)]
struct Survey {
    request: OpenRequest,
    answer: Option<Result<Inventory, CameraError>>,
    /// The caller has taken the successful inventory before deciding to open.
    accepted: bool,
}

/// A running camera process.
///
/// Requests return at once, and [`Self::next`] returns their answers. Dropping
/// this kills the process.
#[derive(Debug)]
pub struct CameraProcess<'a> {
    launch: LaunchId,
    supervisor: &'a mut Supervisor,
    /// Present until the end.
    child: Option<Child>,
    connection: Arc<Connection>,
    arrivals: Receiver,
    reader: Option<JoinHandle<()>>,
    /// Closing the channel ends the thread.
    life: Option<(mpsc::Sender<()>, JoinHandle<()>)>,
    /// Present while the process can write to it.
    pool: Option<ImagePool>,
    /// Mapped during the initial open, kept out of the grant and start paths.
    staged: Option<ImagePool>,
    /// How many pools were handed over. This is the number of the last handover.
    handovers: u64,
    /// Whether [`Self::end`] was called.
    is_ending: bool,
    expected: Expectations,
    failure: Option<Failure>,
    /// The actual request, including output settings absent from the readback.
    open_request: Option<OpenRequest>,
    survey: Option<Survey>,
    opening: Option<Result<Opened, OpenRefusal>>,
    /// From the answer to a start until the answer to its stop.
    is_capturing: bool,
    /// Only a confirmed stop of this capture permits an early pool return.
    stopped_cleanly: bool,
    /// The times of the capture that was started last.
    running: CaptureTimes,
    /// The times in a request to start that has no answer yet.
    requested: Option<CaptureTimes>,
    /// The limit in the last request to stop.
    stopping: Duration,
    /// Whether the process has told of something that it did with the board.
    has_used_board: bool,
    /// The last message, once it has arrived.
    closed: Option<Option<ReleaseReport>>,
    /// Whether the process has broken no rule. Otherwise nothing that it says about the
    /// outputs or the image slots counts.
    is_trusted: bool,
}

/// The times that a request to start a capture contains.
#[derive(Clone, Copy, Debug, Default)]
struct CaptureTimes {
    /// For the first image of a group, and then for the others.
    group: Duration,
    /// Between the readings of the counts.
    quiet: Duration,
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
        let (sender, arrivals, progress) = inbox();
        let (life, ended) = mpsc::channel();
        let shown = Arc::clone(&connection);
        let showing = thread::Builder::new()
            .name("sign of life".to_owned())
            .spawn(move || shown.show_life(&ended, || progress.read()))?;
        let source = Arc::clone(&connection);
        let reader = thread::Builder::new()
            .name("camera messages".to_owned())
            .spawn(move || read(&source, &sender))?;
        Ok(Self {
            launch: LaunchId::default(),
            supervisor,
            child: Some(child),
            connection,
            arrivals,
            reader: Some(reader),
            life: Some((life, showing)),
            pool: None,
            staged: None,
            handovers: 0,
            is_ending: false,
            expected: Expectations::default(),
            failure: None,
            open_request: None,
            survey: None,
            opening: None,
            is_capturing: false,
            stopped_cleanly: false,
            running: CaptureTimes::default(),
            requested: None,
            stopping: Duration::ZERO,
            has_used_board: false,
            closed: None,
            is_trusted: true,
        })
    }

    /// The identity shared by this process, its end and any cleanup it needs.
    pub fn launch(&self) -> &LaunchId {
        &self.launch
    }

    pub fn id(&self) -> u32 {
        self.child.as_ref().map_or(0, Child::id)
    }

    /// Asks for the inventory while retaining the connection for an optional
    /// matching [`Self::open`]. Drive [`Self::next`] until [`Self::take_survey`]
    /// returns an answer. Close the process even if the survey fails.
    pub fn survey(&mut self, request: OpenRequest) -> Result<(), RequestError> {
        if self.open_request.is_some() || self.survey.is_some() {
            return Err(RequestError::AskedBefore);
        }
        // As with a direct open, the driver checks the output bank before
        // connecting. A standalone inventory has no such step.
        let limit = self.supervisor.limits.open;
        self.request(Operation::Survey, limit, ToCameras::Survey(request.clone()))?;
        self.survey = Some(Survey {
            request,
            answer: None,
            accepted: false,
        });
        Ok(())
    }

    /// Takes the inventory once. A failed survey cannot be followed by an open.
    pub fn take_survey(&mut self) -> Option<Result<Inventory, CameraError>> {
        let survey = self.survey.as_mut()?;
        let answer = survey.answer.take()?;
        survey.accepted = answer.is_ok();
        Some(answer)
    }

    /// Starts a fresh diagnostic history before opening the surveyed cameras.
    pub fn finish_survey_output(&mut self) -> Output {
        if self.failure.is_none()
            && self.open_request.is_none()
            && self.survey.as_ref().is_some_and(|survey| survey.accepted)
            && let Some(child) = &self.child
        {
            return child.take_output();
        }
        Output::default()
    }

    /// Asks for the cameras with these settings. A process does this once, and
    /// [`Event::Opened`] is the answer.
    pub fn open(&mut self, request: OpenRequest) -> Result<(), RequestError> {
        if self.open_request.is_some() {
            return Err(RequestError::AskedBefore);
        }
        if let Some(survey) = &self.survey {
            if self.expected.has(Operation::Survey) || survey.answer.is_some() {
                return Err(RequestError::NotAnsweredYet(Operation::Survey));
            }
            if !survey.accepted || self.failure.is_some() {
                return Err(RequestError::AskedBefore);
            }
            if request != survey.request {
                return Err(RequestError::DifferentRequest);
            }
        }
        let limit = self.supervisor.limits.open;
        self.request(Operation::Open, limit, ToCameras::Open(request.clone()))?;
        self.open_request = Some(request);
        Ok(())
    }

    /// The request sent to this process. The readback alone cannot identify
    /// the routing of the front outputs or a swap of equally configured cameras.
    pub fn open_request(&self) -> Option<&OpenRequest> {
        self.open_request.as_ref()
    }

    /// The successful open response from this process, once received.
    pub fn opened(&self) -> Option<&Opened> {
        self.opening.as_ref()?.as_ref().ok()
    }

    /// The unsuccessful open response, including whatever was read back.
    /// The process must still be closed and its release checked.
    pub fn refusal(&self) -> Option<&OpenRefusal> {
        self.opening.as_ref()?.as_ref().err()
    }

    /// Lets the process fill the slots of the pool until it is requested back.
    /// [`Self::start_capture`] and [`Self::next`] grant those that are free.
    pub fn hand_over(&mut self, pool: ImagePool) -> Result<(), HandOverRefused> {
        let reason = if self.pool.is_some() || self.staged.is_some() {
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
        self.handovers += 1;
        let handover = self.handovers;
        self.write(|socket| {
            let take = encode(ToCameras::TakePool { handover }).map_err(io::Error::other)?;
            send_all(socket, &take)?;
            pool.send_to(socket)
        });
        self.stopped_cleanly = false;
        self.pool = Some(pool);
        Ok(())
    }

    /// Ask the reader to map the initial image pool while the camera worker
    /// opens the cameras. No slots are granted until [`Self::accept_pool`].
    /// Drive [`Self::next`] for both [`Event::Opened`] and [`Self::prepared_pool`].
    pub fn prepare_pool(&mut self, pool: ImagePool) -> Result<(), HandOverRefused> {
        if self.handovers != 0 || !self.expected.has(Operation::Open) {
            return Err(HandOverRefused {
                pool,
                reason: "image memory can only be prepared during the initial open",
            });
        }
        self.hand_over(pool)?;
        self.staged = self.pool.take();
        Ok(())
    }

    /// Inspect only the initial pool's metadata once the helper confirms the
    /// mapping. Camera settings may still be pending. This grants no slots or
    /// permission to write. Callers must not call [`ImagePool::grant`] here.
    /// Verify the layout before calling [`Self::accept_pool`].
    pub fn prepared_pool(&self) -> Option<&ImagePool> {
        self.staged
            .as_ref()
            .filter(|_| !self.expected.has(Operation::TakePool))
    }

    /// Enable normal grants and capture after verifying the applied settings
    /// against [`Self::prepared_pool`]. Both requests must have succeeded.
    pub fn accept_pool(&mut self) -> Result<(), RequestError> {
        if self.staged.is_none() || self.failure.is_some() {
            return Err(RequestError::NoPool);
        }
        if self.expected.has(Operation::Open) {
            return Err(RequestError::NotAnsweredYet(Operation::Open));
        }
        if self.opened().is_none() {
            return Err(RequestError::NoPool);
        }
        if self.expected.has(Operation::TakePool) {
            return Err(RequestError::NotAnsweredYet(Operation::TakePool));
        }
        self.pool = self.staged.take();
        Ok(())
    }

    /// Looks at the pool that the process has.
    pub fn pool(&self) -> Option<&ImagePool> {
        self.pool.as_ref()
    }

    /// Answered by [`Event::Started`]. The process has the free slots before the first
    /// pulse, but at most 3000 of them. At 210 Hz they last for 14 s, and the others follow
    /// with [`Self::next`]. The images of the pulses are lost while leases hold all slots. An earlier start, a stop or a request
    /// for the pool must have its answer.
    pub fn start_capture(&mut self, capture: StartCapture) -> Result<(), RequestError> {
        if self.pool.is_none() {
            return Err(RequestError::NoPool);
        }
        // Before anything is sent. A pool that was asked back gets no more
        // slots. A stop has to finish before the next start.
        for operation in [Operation::Start, Operation::ReturnPool, Operation::Stop] {
            if self.expected.has(operation) {
                return Err(RequestError::NotAnsweredYet(operation));
            }
        }
        // The process reads this before the start.
        for _ in 0..MESSAGES_AT_A_START {
            self.grant_some();
        }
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
        let id = self.arrivals.starting();
        self.request(Operation::Start, limit, ToCameras::Start(id, capture))?;
        self.stopped_cleanly = false;
        self.requested = Some(requested);
        Ok(())
    }

    /// Answered by [`Event::Stopped`].
    pub fn stop_capture(&mut self, stop: StopCapture) -> Result<(), RequestError> {
        let own = stop.limit;
        self.request(Operation::Stop, self.stop_limit(own), ToCameras::Stop(stop))?;
        self.stopping = own;
        self.expected.end(Operation::DeliverGroup, Instant::now());
        Ok(())
    }

    /// Asks for the pool while no capture runs. Answered by
    /// [`Event::PoolReturned`]. An earlier stop must have its answer.
    pub fn request_pool(&mut self) -> Result<(), RequestError> {
        if self.pool.is_none() {
            return Err(RequestError::NoPool);
        }
        // The process gets no more slots after this, and the last images may still need some.
        if self.expected.has(Operation::Stop) {
            return Err(RequestError::NotAnsweredYet(Operation::Stop));
        }
        let limit = self.supervisor.limits.pool;
        self.request(Operation::ReturnPool, limit, ToCameras::ReturnPool)
    }

    /// Raises the acknowledgement for this long. The camera process lowers it by
    /// itself. Answered by [`Event::AcknowledgementRaised`] and
    /// [`Event::AcknowledgementLowered`], and only then can the next one follow.
    pub fn pulse_acknowledgement(&mut self, length: Duration) -> Result<(), RequestError> {
        let lowering = Operation::LowerAcknowledgement;
        let limit = self.supervisor.limits.acknowledgement;
        let answers = [
            (Operation::RaiseAcknowledgement, limit),
            (lowering, length.saturating_add(limit)),
        ];
        self.request_all(answers, ToCameras::PulseAcknowledgement { length })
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
        // The time that it had goes on as well, because the pulse also ends by itself.
        self.expect(lowering, limit);
        match encode(ToCameras::LowerAcknowledgement) {
            Ok(bytes) => self.send(&bytes),
            Err(error) => self.failure = Some(Failure::WrongMessage(error.to_string())),
        }
    }

    /// Asks for [`Event::BoundaryFound`] with this number, which says that every group whose
    /// images had all arrived by now has come before it. Only the newest request is answered,
    /// and none while the capture delivers nothing, so whoever waits needs a limit.
    pub fn find_boundary(&mut self, request: u64) -> Result<(), RequestError> {
        let Some(capture) = self.arrivals.delivering() else {
            return Ok(());
        };
        let bytes = encode(ToCameras::FindBoundary { capture, request });
        let bytes = bytes.map_err(RequestError::TooLong)?;
        self.send(&bytes);
        Ok(())
    }

    /// What the process has printed so far.
    pub fn output(&self) -> Output {
        self.child.as_ref().map(Child::output).unwrap_or_default()
    }

    /// The next event, or `None` when [`Self::take_survey`] or
    /// [`Self::prepared_pool`] becomes ready or there is no event until then.
    ///
    /// The recorder has to call this all the time. It also grants the free slots, and it
    /// notices requests that are not answered in time. Whatever has arrived by then counts,
    /// so a recorder that was busy takes no healthy process for a hanging one.
    /// From a start until the pulses are known to be off, the process ends itself if nobody
    /// takes its messages for about 11 s. At any other time the recorder may be busy for
    /// longer.
    /// After a failure this returns the same one again.
    pub fn next(&mut self, until: Instant) -> Result<Option<Event>, Failure> {
        while let Some(arrival) = self.receive(until)? {
            let ready = matches!(&arrival.message, Ok(FromCameras::Surveyed(_)))
                || (self.staged.is_some()
                    && matches!(&arrival.message, Ok(FromCameras::PoolTaken { .. })));
            if let Some(event) = self.handle(arrival) {
                return Ok(Some(event));
            }
            if ready && self.failure.is_none() {
                return Ok(None);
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
        self.end(true, None)
    }

    /// Like [`Self::finish`] when no replacement will need the pool. After
    /// a clean stop, let the kernel reclaim the unused image pages while the
    /// camera process closes the board. Wait for both before returning.
    pub fn finish_retiring_pool(mut self) -> End {
        if !self.stopped_cleanly
            || self.failure.is_some()
            || !self.expected.is_idle()
            || self.pool().is_none_or(|pool| pool.usage().retained != 0)
        {
            return self.finish();
        }
        thread::scope(|scope| {
            let (release, returned) = mpsc::channel::<ImagePool>();
            let worker = thread::Builder::new().name("release images".into());
            if worker
                .spawn_scoped(scope, move || drop(returned.recv()))
                .is_err()
            {
                return self.finish();
            }
            self.end(true, Some(release))
        })
    }

    /// Interrupt an unanswered open without waiting for its deadline. This ends
    /// the process as dropping it would, preserving its last messages and the
    /// identity that ties its shutdown to the cleanup.
    ///
    /// Call [`Supervisor::settle`] afterwards, even when stopping the recorder.
    pub fn abort(mut self) -> End {
        self.end(false, None)
    }

    fn request(
        &mut self,
        operation: Operation,
        limit: Duration,
        message: ToCameras,
    ) -> Result<(), RequestError> {
        self.request_all([(operation, limit)], message)
    }

    /// Expects every answer before it sends the request, because an answer can arrive before
    /// the sending returns.
    fn request_all<const N: usize>(
        &mut self,
        answers: [(Operation, Duration); N],
        message: ToCameras,
    ) -> Result<(), RequestError> {
        for (operation, _) in answers {
            if self.expected.has(operation) {
                return Err(RequestError::NotAnsweredYet(operation));
            }
        }
        let bytes = encode(message).map_err(RequestError::TooLong)?;
        for (operation, limit) in answers {
            if operation == Operation::Stop {
                self.arrivals.stopping();
            }
            self.expect(operation, limit);
        }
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

    fn check_keeper(&mut self) {
        if self.failure.is_none()
            && self
                .supervisor
                .keeper
                .as_ref()
                .is_some_and(|keeper| keeper.lost())
        {
            self.failure = Some(Failure::KeeperLost);
        }
    }

    fn write(&mut self, message: impl FnOnce(&UnixStream) -> Result<(), SendError>) {
        self.check_keeper();
        if self.failure.is_none()
            && let Err(error) = self.connection.write(message)
        {
            self.failure = Some(sending_failed(&error));
        }
    }

    fn grant(&mut self) {
        if self.is_starved() {
            // The process cannot be late with a group for which it has no slot.
            self.expected.renew(Operation::DeliverGroup, Instant::now());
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

    /// Whether the process waits for slots that the recorder has. The groups that nobody has
    /// taken yet still count as granted.
    fn is_starved(&self) -> bool {
        let filled = self.arrivals.groups();
        let no_slot = |pool: &ImagePool| pool.usage().granted as usize <= filled;
        self.expected.want_slots(self.is_ending) && self.pool.as_ref().is_some_and(no_slot)
    }

    /// How long a stop may take that has this limit itself.
    fn stop_limit(&self, own: Duration) -> Duration {
        // The last pair of readings can begin at the end of the limit, and the second one can
        // wait as long as the pause between them for an image that is being taken.
        // The answer to a start can still be on its way.
        let requested = self.requested.unwrap_or_default();
        let quiet = self.running.quiet.max(requested.quiet);
        let own = own.saturating_add(quiet.saturating_mul(2));
        self.supervisor.limits.stop.saturating_add(own)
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
            self.check_keeper();
            self.grant();
            if let Some(failure) = &self.failure {
                return Err(failure.clone());
            }
            let overdue = self.expected.overdue(Instant::now()).into_iter();
            let mut missing =
                overdue.filter(|&operation| !self.arrivals.has(|message| ends(message, operation)));
            if let Some(operation) = missing.next() {
                self.failure = Some(Failure::TimedOut(operation));
                continue;
            }
            let wait = if self.is_starved() {
                GRANT_INTERVAL
            } else {
                LONGEST_WAIT
            };
            match self.arrivals.receive(until.min(Instant::now() + wait)) {
                Ok(arrival) => return Ok(Some(arrival)),
                Err(Nothing::More) => self.failure = Some(Failure::Ended),
                Err(Nothing::Yet) if until <= Instant::now() => return Ok(None),
                Err(Nothing::Yet) => {}
            }
        }
    }

    /// Checks a message. Some of them are not for the caller, and a wrong one is a
    /// failure.
    fn handle(&mut self, arrival: Arrival) -> Option<Event> {
        let Arrival {
            at,
            arrived,
            message,
        } = arrival;
        let event = message.and_then(|message| self.event(message, at, arrived));
        event.unwrap_or_else(|text| {
            self.is_trusted = false;
            // A contradiction can arrive while draining after an apparent
            // process death. It rules out a restart even after cleanup.
            if !matches!(self.failure, Some(Failure::WrongMessage(_))) {
                self.failure = Some(Failure::WrongMessage(text));
            }
            None
        })
    }

    /// `at` and `arrived` are the same time.
    fn event(
        &mut self,
        message: FromCameras,
        at: MonotonicNanos,
        arrived: Instant,
    ) -> Result<Option<Event>, String> {
        if self.closed.is_some() {
            return Err("something followed the last message".to_owned());
        }
        Ok(Some(match message {
            FromCameras::Surveyed(result) => {
                self.answered(Operation::Survey, arrived)?;
                self.has_used_board |= result.as_ref().map_or_else(implies_board_use, |_| true);
                let Some(survey) = self.survey.as_mut() else {
                    return Err("a survey was reported that nobody asked for".to_owned());
                };
                survey.answer = Some(result);
                return Ok(None);
            }
            FromCameras::Opened(result) => {
                self.answered(Operation::Open, arrived)?;
                self.has_used_board |= match &result {
                    Ok(_) => true,
                    Err(refusal) => refusal.readback.is_some() || implies_board_use(&refusal.error),
                };
                self.opening = Some(result.clone());
                Event::Opened(result.map_err(|refusal| refusal.error))
            }
            FromCameras::PoolTaken { handover } => {
                self.check_handover(Some(handover))?;
                self.answered(Operation::TakePool, arrived)?;
                return Ok(None);
            }
            FromCameras::Started(_, result) => {
                self.answered(Operation::Start, arrived)?;
                let requested = self.requested.take().unwrap_or_default();
                // An error can also mean that an earlier capture goes on.
                if result.is_ok() {
                    // A pipelined Start can be refused after Open failed.
                    // A reported success implies board use even if impossible.
                    self.has_used_board = true;
                    if self.opened().is_none() {
                        return Err("a successful start before the cameras opened".to_owned());
                    }
                    self.is_capturing = true;
                    self.running = requested;
                    let is_ending = [Operation::Stop, Operation::Close]
                        .iter()
                        .any(|&operation| self.expected.has(operation));
                    if !is_ending {
                        let limit = self.group_limit();
                        self.expected
                            .expect(Operation::DeliverGroup, limit, arrived);
                    }
                }
                // A stop that waits stops only the capture that is running now.
                let limit = self.stop_limit(self.stopping);
                self.expected.set_limit(Operation::Stop, limit);
                Event::Started(result)
            }
            FromCameras::Stopped(_, result) => {
                self.answered(Operation::Stop, arrived)?;
                self.stopped_cleanly = self.is_capturing
                    && result.as_ref().is_ok_and(|end| {
                        end.triggers_stopped.is_ok()
                            && end.acquisition_stopped.is_ok()
                            && end.boundaries.settled()
                            && end.has_last_counters
                    });
                self.is_capturing = false;
                Event::Stopped(result.map(Box::new))
            }
            FromCameras::PoolReturned { handover, result } => {
                self.check_handover(handover)?;
                self.answered(Operation::ReturnPool, arrived)?;
                if !self.is_trusted {
                    // The slots stay here until the process has ended.
                    return Err("image slots came back after a wrong message".to_owned());
                }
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
                self.answered(Operation::RaiseAcknowledgement, arrived)?;
                if result.as_ref().is_err_and(SwitchError::was_refused) {
                    self.expected.end(Operation::LowerAcknowledgement, arrived);
                } else {
                    self.has_used_board = true;
                }
                Event::AcknowledgementRaised(result)
            }
            FromCameras::AcknowledgementLowered(result) => {
                self.answered(Operation::LowerAcknowledgement, arrived)?;
                Event::AcknowledgementLowered(result)
            }
            FromCameras::Closed(report) => {
                // It also comes without a request, if the process has to end. Nothing can be
                // asked of it any more then, also if it hangs before its end.
                if !self.expected.has(Operation::Close) {
                    self.failure.get_or_insert(Failure::Ended);
                }
                self.expected.end(Operation::Close, arrived);
                let denies_use = report.is_none()
                    && (self.has_used_board || self.expected.has(Operation::Survey));
                self.closed = Some(report);
                if denies_use {
                    return Err("it has not used the board that it had opened".to_owned());
                }
                return Ok(None);
            }
            FromCameras::CleanedUp(_) => {
                return Err("a cleanup was reported that nobody asked for".to_owned());
            }
            FromCameras::Found(_) => {
                return Err("cameras were reported that nobody asked for".to_owned());
            }
            // Capture reports can precede Started, but never a successful
            // Opened. This also applies while draining a failed open.
            _ if self.opened().is_none() => {
                return Err("a capture report before the cameras opened".to_owned());
            }
            FromCameras::Group(_, group) => {
                // The first ones can come before the answer to the start.
                if !self.is_capturing && !self.expected.can_answer(Operation::Start, arrived) {
                    return Err("a group outside of a capture".to_owned());
                }
                self.expected.renew(Operation::DeliverGroup, arrived);
                Event::Group(self.accept(group, at)?)
            }
            FromCameras::BoundaryFound { request, .. } => Event::BoundaryFound { request },
            FromCameras::SlotWait(_) => Event::SlotWait,
            FromCameras::Counters(_, report) => Event::Counters(report),
            FromCameras::Pulses(_, reading) => Event::Pulses(reading),
            FromCameras::LinkErrors(_, errors) => Event::LinkErrors(errors),
            FromCameras::Input(_, samples) => Event::Input(samples),
            FromCameras::InputPaused { from, to, .. } => Event::InputPaused { from, to },
            FromCameras::InputFailed(_, error) => Event::InputFailed(error),
            FromCameras::Fault(_, fault) => {
                self.expected.end(Operation::DeliverGroup, arrived);
                Event::Fault(fault)
            }
        }))
    }

    fn answered(&mut self, operation: Operation, arrived: Instant) -> Result<(), String> {
        if self.expected.answer(operation, arrived) {
            Ok(())
        } else {
            Err(format!("an answer to {operation} that nobody asked for"))
        }
    }

    /// A late answer for an earlier pool says nothing about the one that the process has.
    fn check_handover(&self, handover: Option<u64>) -> Result<(), String> {
        if handover == Some(self.handovers) {
            Ok(())
        } else {
            Err("an answer about other image slots than those of the last handover".to_owned())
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
            slot_ns: group.slot_ns,
            copy_ns: group.copy_ns,
            finished: group.finished,
            arrived,
        })
    }

    fn end(&mut self, ask: bool, release: Option<mpsc::Sender<ImagePool>>) -> End {
        let closing = Phase::start();
        let limits = self.supervisor.limits.clone();
        let mut events = Vec::new();
        self.is_ending = true;
        if ask && self.failure.is_none() {
            self.expected.end(Operation::DeliverGroup, Instant::now());
            if release.is_some() {
                self.expected
                    .expect_return_and_close(limits.close, Instant::now());
                self.write(|socket| {
                    let mut bytes = encode(ToCameras::ReturnPool).map_err(io::Error::other)?;
                    bytes.extend(encode(ToCameras::Close).map_err(io::Error::other)?);
                    Ok(send_all(socket, &bytes)?)
                });
            } else {
                // Nothing of this kind is outstanding, and the message is short.
                let _ = self.request(Operation::Close, limits.close, ToCameras::Close);
            }
            // The requests limit the time.
            while self.closed.is_none()
                && let Ok(Some(arrival)) = self.receive(after(Duration::MAX))
            {
                // Only a trusted answer for the current handover can return
                // the pool. A failed return leaves it here until process exit.
                match (self.handle(arrival), &release) {
                    (Some(Event::PoolReturned(Ok(pool))), Some(worker))
                        if pool.usage().retained == 0 =>
                    {
                        let _ = worker.send(pool);
                    }
                    (event, _) => events.extend(event),
                }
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

        // Whoever contradicts itself or breaks the rules is not believed.
        let is_trusted = self.is_trusted;
        let release = self.closed.take().filter(|_| is_trusted);
        let outputs = match &release {
            // Counts more than a report, which can be from before a late call.
            _ if exit == Exit::Reason(ExitReason::OutputsUnknown) => Outputs::Unknown,
            Some(None) => Outputs::Untouched,
            Some(Some(report)) if report.outputs_are_safe() => Outputs::Safe,
            None if self.open_request.is_none() && self.survey.is_none() && is_trusted => {
                Outputs::Untouched
            }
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
        let mut pool = self.pool.take().or_else(|| self.staged.take());
        if exit == Exit::StillRunning {
            pool = None;
            self.supervisor.stuck = Some(crate::child::Stuck::Running(child));
        } else {
            if let Some(pool) = &pool {
                pool.reclaim_granted();
            }
            match outputs {
                Outputs::Unknown => self.supervisor.begin_clean_up(Some(self.launch.clone())),
                Outputs::Safe => self.supervisor.retired(given_back),
                Outputs::Untouched => self.supervisor.untouched(),
            }
        }
        // Includes the child wait, not a concurrent pool retirement worker.
        closing.end("recorder-close", None, None);
        End {
            launch: self.launch.clone(),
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
            mem::drop(self.end(false, None));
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

// A scan for missing cameras or a setting read requires the board even
// without a complete readback.
const fn implies_board_use(error: &CameraError) -> bool {
    matches!(
        error,
        CameraError::SettingDiffers { .. } | CameraError::CamerasMissing { .. }
    )
}

/// Whether an operation is over with this message.
const fn ends(message: &FromCameras, operation: Operation) -> bool {
    match message {
        FromCameras::Surveyed(_) => matches!(operation, Operation::Survey),
        FromCameras::Opened(_) => matches!(operation, Operation::Open),
        FromCameras::PoolTaken { .. } => matches!(operation, Operation::TakePool),
        FromCameras::Started(..) => matches!(operation, Operation::Start),
        FromCameras::Group(..) | FromCameras::Fault(..) => {
            matches!(operation, Operation::DeliverGroup)
        }
        FromCameras::Stopped(..) => matches!(operation, Operation::Stop),
        FromCameras::PoolReturned { .. } => matches!(operation, Operation::ReturnPool),
        FromCameras::AcknowledgementRaised(_) => {
            matches!(operation, Operation::RaiseAcknowledgement)
        }
        FromCameras::AcknowledgementLowered(_) => {
            matches!(operation, Operation::LowerAcknowledgement)
        }
        // Nothing else follows.
        FromCameras::Closed(_) => true,
        _ => false,
    }
}

/// Receives messages as soon as they arrive, so that their time is right.
fn read(connection: &Connection, arrivals: &Sender) {
    let mut reader = MessageReader::new();
    let mut has_closed = false;
    loop {
        let message = match reader.read(connection.socket()) {
            Ok(Some(message)) => Ok(message),
            // Nothing at all may follow the last message.
            Err(error @ ReadError::CutOff) if has_closed => Err(error.to_string()),
            // A process that dies can leave a part of a message, or messages that it
            // has not read, which is an error here.
            Ok(None) | Err(ReadError::Io(_) | ReadError::CutOff) => return,
            Err(error) => Err(error.to_string()),
        };
        has_closed |= matches!(message, Ok(FromCameras::Closed(_)));
        let arrival = Arrival {
            at: MonotonicNanos::now(),
            arrived: Instant::now(),
            message,
        };
        if !arrivals.send(arrival) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use cam_recorder_camera_protocol::Role;

    use super::*;
    use crate::{CameraProgram, Limits};

    #[test]
    fn a_slot_wait_neither_uses_a_grant_nor_answers_the_group_watchdog() {
        let (sender, receiver, _) = inbox();
        let capture = receiver.starting();
        assert!(sender.send(Arrival {
            at: MonotonicNanos::now(),
            arrived: Instant::now(),
            message: Ok(FromCameras::SlotWait(capture)),
        }));
        assert_eq!(receiver.groups(), 0);
        assert!(!receiver.has(|message| ends(message, Operation::DeliverGroup)));
    }

    /// The process is quicker than this side, which other threads can hold up. Here they do
    /// until both answers have arrived.
    #[test]
    fn answers_that_arrive_while_the_request_is_being_sent_count() {
        let program = CameraProgram {
            path: "/bin/sh".into(),
            arguments: ["-c", "exec sleep 60"].map(Into::into).into(),
            ..CameraProgram::default()
        };
        // The supervisor locks it.
        let device = tempfile::NamedTempFile::new().unwrap();
        let mut supervisor = Supervisor::new(program, device.path(), Limits::default()).unwrap();
        let (child, _) =
            Child::start(&supervisor.program, Role::Serve, &supervisor.device, None).unwrap();
        let (socket, theirs) = UnixStream::pair().unwrap();
        let mut process = CameraProcess::new(&mut supervisor, child, socket).unwrap();

        let connection = Arc::clone(&process.connection);
        let (held, is_held) = mpsc::channel();
        let answering = thread::spawn(move || {
            let answer = |_: &UnixStream| {
                held.send(()).unwrap();
                // Long enough for the request to get here.
                thread::sleep(Duration::from_millis(500));
                let switched = Switched {
                    started: MonotonicNanos(3),
                    completed: MonotonicNanos(4),
                };
                for message in [
                    FromCameras::AcknowledgementRaised(Ok(switched)),
                    FromCameras::AcknowledgementLowered(Ok(switched)),
                ] {
                    send_all(&theirs, &encode(message).unwrap())?;
                }
                thread::sleep(Duration::from_millis(200));
                Ok::<_, io::Error>(())
            };
            connection.write(answer).unwrap();
            theirs
        });
        is_held.recv().unwrap();
        process
            .pulse_acknowledgement(Duration::from_millis(1))
            .unwrap();
        let _theirs = answering.join().unwrap();
        let mut next = || process.next(after(Duration::from_secs(30)));
        let raised = next();
        assert!(
            matches!(raised, Ok(Some(Event::AcknowledgementRaised(Ok(_))))),
            "{raised:?}"
        );
        let lowered = next();
        assert!(
            matches!(lowered, Ok(Some(Event::AcknowledgementLowered(Ok(_))))),
            "{lowered:?}"
        );
    }
}
