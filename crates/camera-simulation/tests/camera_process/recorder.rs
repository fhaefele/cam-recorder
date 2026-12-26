//! A recorder that sends whatever a test wants.

use std::{
    io::{Read, Write},
    os::{
        fd::OwnedFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Child, Command, ExitStatus, Stdio},
    time::Duration,
};

use cam_recorder_camera_protocol::{
    CaptureFault, CompletedGroup, ExitReason, FromCameras, Hello, MessageReader, OpenRequest,
    Opened, Role, StartCapture, ToCameras, encode,
};
use cam_recorder_camera_simulation::Script;
use cam_recorder_images::{ImageLease, ImagePool};

use rustix::process::{Pid, Signal, kill_process};

use crate::support::{Bench, PATIENCE, PROGRAM, START, eventually, pool};

pub struct Recorder {
    pub process: Child,
    pub socket: UnixStream,
    reader: MessageReader,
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
        let (socket, theirs) = UnixStream::pair().unwrap();
        socket.set_read_timeout(Some(PATIENCE)).unwrap();
        let process = Command::new(PROGRAM)
            .args([&script.into_argument(), request])
            .stdin(OwnedFd::from(theirs))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        Self {
            process,
            socket,
            reader: MessageReader::new(),
        }
    }

    pub fn start(script: Script) -> Self {
        let mut recorder = Self::silent(script, Role::Serve);
        recorder.write(&Hello::of_this_process().into_bytes());
        let mut hello = [0; Hello::BYTES];
        recorder.socket.read_exact(&mut hello).unwrap();
        let hello = Hello::from_bytes(&hello).unwrap();
        assert_eq!(hello.process_id, recorder.process.id());
        recorder
    }

    pub fn write(&mut self, bytes: &[u8]) {
        self.socket.write_all(bytes).unwrap();
    }

    pub fn send(&mut self, message: ToCameras) {
        self.write(&encode(message).unwrap());
    }

    /// The next message, or `None` after the last one.
    pub fn receive(&mut self) -> Option<FromCameras> {
        self.reader.read(&self.socket).unwrap()
    }

    /// The next message that is not a report of the counters, which come at any
    /// time.
    pub fn next(&mut self) -> FromCameras {
        loop {
            match self.receive() {
                Some(FromCameras::Counters(_)) => {}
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
        self.send(ToCameras::TakePool);
        pool.send_to(&self.socket).unwrap();
        assert_eq!(self.next(), FromCameras::PoolTaken);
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
                FromCameras::PoolReturned(_) => return messages,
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
        self.reader.read(&self.socket).ok().flatten()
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
    pub pulse_count: Option<u64>,
}

pub fn accept(pool: &ImagePool, group: CompletedGroup) -> (CompletedGroupFacts, ImageLease) {
    let CompletedGroup {
        slot,
        frames,
        pulse_count,
        ..
    } = group;
    let images = pool.accept(slot).unwrap();
    let facts = CompletedGroupFacts {
        frames,
        pulse_count,
    };
    (facts, images)
}

impl Bench {
    /// Lets the board be as a killed process left it.
    pub fn leave_outputs_on(&self) {
        let board = self.script().board.unwrap();
        std::fs::write(board, "pulses on\nacknowledgement high\n").unwrap();
        assert!(!self.board().is_safe());
    }
}
