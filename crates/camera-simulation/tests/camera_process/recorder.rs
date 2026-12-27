//! A recorder that sends whatever a test wants.

use std::{
    io::{Read, Write},
    os::{
        fd::OwnedFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
    },
    thread,
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{
    CaptureFault, CompletedGroup, ExitReason, FromCameras, Hello, MessageReader, OpenRequest,
    Opened, Role, StartCapture, ToCameras, encode,
};
use cam_recorder_camera_simulation::Script;
use cam_recorder_images::{ImageLease, ImagePool};

use rustix::{
    net::sockopt,
    process::{Pid, Signal, kill_process},
};

use crate::support::{Bench, PATIENCE, PROGRAM, START, eventually, pool};

/// Much more often than needed, so that a busy machine does not matter.
const ALIVE_INTERVAL: Duration = Duration::from_millis(100);

pub struct Recorder {
    pub process: Child,
    pub socket: UnixStream,
    reader: MessageReader,
    /// How many pools it has handed over.
    pub handovers: u64,
    life: Arc<Life>,
}

/// What the thread needs that gives the sign of life. It ends when the recorder
/// drops this.
struct Life {
    socket: UnixStream,
    /// How many messages the recorder has read.
    read: AtomicU64,
    /// No other message may come between the parts of one.
    writing: Mutex<()>,
    is_frozen: AtomicBool,
}

impl Life {
    fn new(socket: &UnixStream) -> Arc<Self> {
        Arc::new(Self {
            socket: socket.try_clone().unwrap(),
            read: AtomicU64::new(0),
            writing: Mutex::new(()),
            is_frozen: AtomicBool::new(false),
        })
    }

    /// Returns false if nobody listens any more.
    fn show(&self) -> bool {
        let _writing = self.writing.lock().unwrap();
        let read = self.read.load(SeqCst);
        let alive = encode(ToCameras::Alive { read }).unwrap();
        self.is_frozen.load(SeqCst) || (&self.socket).write_all(&alive).is_ok()
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // Does nothing if the process has ended.
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Recorder {
    /// Starts a process that waits for the first bytes of the recorder.
    pub fn silent(script: Script, role: Role) -> Self {
        Self::asking_for(script, role.argument())
    }

    /// With any last argument for the program.
    pub fn asking_for(script: Script, request: &str) -> Self {
        Self::spawn(script, request, Stdio::null())
    }

    fn spawn(script: Script, request: &str, errors: Stdio) -> Self {
        Self::connected(script, request, errors, UnixStream::pair().unwrap())
    }

    fn connected(
        script: Script,
        request: &str,
        errors: Stdio,
        (socket, theirs): (UnixStream, UnixStream),
    ) -> Self {
        socket.set_read_timeout(Some(PATIENCE)).unwrap();
        let process = Command::new(PROGRAM)
            .args([&script.into_argument(), request])
            .stdin(OwnedFd::from(theirs))
            .stdout(Stdio::null())
            .stderr(errors)
            .process_group(0)
            .spawn()
            .unwrap();
        Self {
            process,
            life: Life::new(&socket),
            socket,
            reader: MessageReader::new(),
            handovers: 0,
        }
    }

    pub fn start(script: Script) -> Self {
        Self::start_with_errors(script, Stdio::null())
    }

    /// Lets the process write its errors to `errors`.
    pub fn start_with_errors(script: Script, errors: Stdio) -> Self {
        Self::spawn(script, Role::Serve.argument(), errors).greeted()
    }

    /// Only a few messages that nobody has read leave the process.
    pub fn start_with_little_room(script: Script) -> Self {
        let pair = UnixStream::pair().unwrap();
        sockopt::set_socket_send_buffer_size(&pair.1, 1).unwrap();
        Self::connected(script, Role::Serve.argument(), Stdio::null(), pair).greeted()
    }

    fn greeted(mut self) -> Self {
        let recorder = &mut self;
        recorder.write(&Hello::of_this_process().into_bytes());
        let mut hello = [0; Hello::BYTES];
        recorder.socket.read_exact(&mut hello).unwrap();
        let hello = Hello::from_bytes(&hello).unwrap();
        assert_eq!(hello.process_id, recorder.process.id());
        let life = Arc::downgrade(&recorder.life);
        thread::spawn(move || {
            while life.upgrade().is_some_and(|life| life.show()) {
                thread::sleep(ALIVE_INTERVAL);
            }
        });
        self
    }

    /// From now on it does nothing by itself, like a program that was stopped.
    pub fn freeze(&self) {
        self.life.is_frozen.store(true, SeqCst);
        // One that was under way is complete now.
        drop(self.life.writing.lock().unwrap());
    }

    pub fn write(&mut self, bytes: &[u8]) {
        let _writing = self.life.writing.lock().unwrap();
        self.socket.write_all(bytes).unwrap();
    }

    pub fn send(&mut self, message: ToCameras) {
        self.write(&encode(message).unwrap());
    }

    /// The next message, or `None` after the last one.
    pub fn receive(&mut self) -> Option<FromCameras> {
        let message = self.reader.read(&self.socket).unwrap();
        self.count(message)
    }

    fn count(&self, message: Option<FromCameras>) -> Option<FromCameras> {
        message.inspect(|_| {
            self.life.read.fetch_add(1, SeqCst);
        })
    }

    /// The next message that is not a reading of counters. They come at any time, and those of
    /// the connections after each stop.
    pub fn next(&mut self) -> FromCameras {
        let give_up = Instant::now() + PATIENCE;
        loop {
            match self.receive() {
                Some(
                    FromCameras::Counters(_) | FromCameras::Pulses(_) | FromCameras::LinkErrors(_),
                ) => {
                    assert!(Instant::now() < give_up, "nothing but counters arrives");
                }
                Some(message) => return message,
                None => panic!("the camera process ended"),
            }
        }
    }

    pub fn open(&mut self, request: &OpenRequest) -> Opened {
        self.send(ToCameras::Open(request.clone()));
        match self.next() {
            FromCameras::Opened(Ok(opened)) => opened,
            other => panic!("unexpected {other:?}"),
        }
    }

    pub fn hand_over(&mut self, pool: &ImagePool) {
        self.handovers += 1;
        let handover = self.handovers;
        {
            let _writing = self.life.writing.lock().unwrap();
            let take = encode(ToCameras::TakePool { handover }).unwrap();
            self.socket.write_all(&take).unwrap();
            pool.send_to(&self.socket).unwrap();
        }
        assert_eq!(self.next(), FromCameras::PoolTaken { handover });
    }

    /// Lets the process fill all free slots.
    pub fn grant(&mut self, pool: &ImagePool) {
        let grants: Vec<_> = std::iter::from_fn(|| pool.grant()).collect();
        self.send(ToCameras::Grants(grants));
    }

    /// Opens the cameras and starts a capture into a pool with this many slots.
    pub fn capture(&mut self, request: &OpenRequest, slots: u32, start: StartCapture) -> ImagePool {
        let opened = self.open(request);
        let pool = pool(request.slot_layout(&opened.applied).unwrap(), slots);
        self.hand_over(&pool);
        self.grant(&pool);
        self.send(ToCameras::Start(start));
        pool
    }

    pub fn default_capture(&mut self, request: &OpenRequest) -> ImagePool {
        self.capture(request, 6, START)
    }

    /// Waits for the answer to the start and drops the groups before it. After a refusal nothing
    /// would come that a test waits for.
    pub fn wait_until_started(&mut self) {
        loop {
            match self.next() {
                FromCameras::Started(Ok(_)) => return,
                FromCameras::Group(_) | FromCameras::Input(_) | FromCameras::InputPaused { .. } => {
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    /// The next group, whose slot is granted again when the images are dropped.
    pub fn group(&mut self, pool: &ImagePool) -> (CompletedGroupFacts, ImageLease) {
        self.grant(pool);
        loop {
            match self.next() {
                FromCameras::Group(group) => return accept(pool, group),
                FromCameras::Started(Ok(_)) => {}
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    /// The next message, which has to be a fault. The answer to the start may still come
    /// before it.
    pub fn fault(&mut self) -> CaptureFault {
        loop {
            match self.next() {
                FromCameras::Fault(fault) => return fault,
                FromCameras::Started(Ok(_)) => {}
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    /// Everything that the process sent before it handled this call. The counters
    /// are left out. A capture has to run.
    pub fn until_now(&mut self) -> Vec<FromCameras> {
        self.send(ToCameras::ReturnPool);
        let mut messages = Vec::new();
        loop {
            match self.next() {
                FromCameras::PoolReturned { .. } => return messages,
                message => messages.push(message),
            }
        }
    }

    /// Everything until the process has ended.
    pub fn until_end(&mut self) -> Vec<FromCameras> {
        std::iter::from_fn(|| self.receive_if_any()).collect()
    }

    /// As [`Self::receive`], for a process that may end without reading everything,
    /// which resets the connection.
    pub fn receive_if_any(&mut self) -> Option<FromCameras> {
        let message = self.reader.read(&self.socket).ok().flatten();
        self.count(message)
    }

    pub fn raise_acknowledgement(&mut self, length: Duration) {
        self.send(ToCameras::PulseAcknowledgement { length });
    }

    pub fn signal(&self, signal: Signal) {
        let id = Pid::from_raw(self.process.id().try_into().unwrap()).unwrap();
        kill_process(id, signal).unwrap();
    }

    /// The reason why the process ends.
    pub fn reason(&mut self) -> Option<ExitReason> {
        self.wait().code().and_then(ExitReason::from_code)
    }

    pub fn wait(&mut self) -> ExitStatus {
        eventually("the end of the camera process", || {
            self.process.try_wait().unwrap()
        })
    }

    /// Ends the recorder's side as its death would.
    pub fn die(&mut self) {
        let (other, _) = UnixStream::pair().unwrap();
        self.life = Life::new(&other);
        self.socket = other;
    }
}

/// A group without its slot.
#[derive(Debug)]
pub struct CompletedGroupFacts {
    pub frames: std::collections::BTreeMap<
        cam_recorder_model::CameraName,
        cam_recorder_camera_protocol::Frame,
    >,
}

pub fn accept(pool: &ImagePool, group: CompletedGroup) -> (CompletedGroupFacts, ImageLease) {
    let CompletedGroup { slot, frames, .. } = group;
    let images = pool.accept(slot).unwrap();
    let facts = CompletedGroupFacts { frames };
    (facts, images)
}

impl Bench {
    /// Lets the board be as a killed process left it.
    pub fn leave_outputs_on(&self) {
        let board = self.script().board.unwrap();
        std::fs::write(
            board,
            "pulses on\nacknowledgement high\ntrigger output follows the pulses\n",
        )
        .unwrap();
        assert!(!self.board().is_safe());
    }
}
