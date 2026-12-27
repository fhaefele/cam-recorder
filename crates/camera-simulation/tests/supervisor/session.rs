//! Steps that most tests of the supervisor share.

use std::{
    collections::BTreeMap,
    path::Path,
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{Frame, OpenRequest, Opened, StartCapture};
use cam_recorder_camera_simulation::Script;
use cam_recorder_camera_supervisor::{
    CameraProcess, CameraProgram, Event, Failure, Group, Limits, Supervisor,
};
use cam_recorder_images::ImagePool;

use crate::support::{Bench, PATIENCE, PROGRAM, assert_images, eventually, pool};

/// Limits for steps that never end. Steps that work take far less, also on a busy
/// computer.
pub fn short_limits() -> Limits {
    let limit = Duration::from_millis(1500);
    Limits {
        open: limit,
        pool: limit,
        start: limit,
        start_camera: Duration::ZERO,
        group: limit,
        stop: limit,
        acknowledgement: limit,
        close: limit,
        ..Limits::default()
    }
}

/// Limits that no test reaches.
pub fn long_limits() -> Limits {
    Limits {
        hello: PATIENCE,
        open: PATIENCE,
        pool: PATIENCE,
        start: PATIENCE,
        start_camera: PATIENCE,
        group: PATIENCE,
        stop: PATIENCE,
        acknowledgement: PATIENCE,
        close: PATIENCE,
        exit: PATIENCE,
        kill: PATIENCE,
        send: PATIENCE,
        clean_up: PATIENCE,
        discover: PATIENCE,
    }
}

pub fn simulated(script: Script) -> CameraProgram {
    CameraProgram {
        path: PROGRAM.into(),
        arguments: vec![script.into_argument().into()],
        environment: vec![],
    }
}

/// A program that a shell runs. `$0` is a file name, and descriptor 0 the socket.
pub fn shell(script: &str, file: &Path) -> CameraProgram {
    CameraProgram {
        path: "/bin/sh".into(),
        arguments: vec!["-c".into(), script.into(), file.into()],
        environment: vec![("SYNTHETIC".into(), "for the program".into())],
    }
}

impl Bench {
    pub fn supervisor(&self, program: CameraProgram, limits: Limits) -> Supervisor {
        let device = self.path("device");
        std::fs::write(&device, "").unwrap();
        // A process that another test is just starting has all files for a moment.
        eventually(
            "the end of an earlier supervisor",
            || match Supervisor::new(program.clone(), &device, limits.clone()) {
                Err(error) if error.is_in_use() => None,
                result => Some(result.unwrap()),
            },
        )
    }
}

/// The next event that is not a reading of counters. They come at any time, and those of the
/// connections after each stop.
pub fn next(process: &mut CameraProcess<'_>) -> Result<Event, Failure> {
    let give_up = Instant::now() + PATIENCE;
    loop {
        match process.next(give_up)? {
            Some(Event::Counters(_) | Event::Pulses(_) | Event::LinkErrors(_)) => {}
            Some(event) => return Ok(event),
            None => panic!("nothing arrived"),
        }
    }
}

pub fn open(process: &mut CameraProcess<'_>, request: &OpenRequest) -> Result<Opened, Failure> {
    process.open(request.clone()).unwrap();
    match next(process)? {
        Event::Opened(Ok(opened)) => Ok(opened),
        other => panic!("unexpected {other:?}"),
    }
}

/// Opens the cameras and starts a capture into a new pool.
pub fn capture(
    process: &mut CameraProcess<'_>,
    request: &OpenRequest,
    slots: u32,
    start: StartCapture,
) -> Result<(), Failure> {
    let opened = open(process, request)?;
    let pool = pool(request.slot_layout(&opened.applied).unwrap(), slots);
    capture_into(process, pool, start);
    Ok(())
}

pub fn capture_into(process: &mut CameraProcess<'_>, pool: ImagePool, start: StartCapture) {
    process.hand_over(pool).unwrap();
    process.start_capture(start).unwrap();
}

/// Waits for the answer to the start. After a refusal nothing would come that a test waits for.
pub fn started(process: &mut CameraProcess<'_>) -> Result<(), Failure> {
    loop {
        match next(process)? {
            Event::Started(Ok(_)) => return Ok(()),
            Event::Group(_) | Event::Input(_) | Event::InputPaused { .. } => {}
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// The next group. Skips the answer to the start.
pub fn group(process: &mut CameraProcess<'_>) -> Result<Group, Failure> {
    loop {
        match next(process)? {
            Event::Group(group) => return Ok(group),
            Event::Started(Ok(_)) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// Checks that these are the images of this pulse, which is also their number.
pub fn assert_group(group: &Group, pulse: u64) {
    for frame in group.frames.values() {
        assert!(matches!(frame, Frame::Delivered(facts) if facts.number == pulse));
    }
    let pulses: BTreeMap<_, _> = group.frames.keys().map(|&camera| (camera, pulse)).collect();
    assert_images(&group.images, &pulses);
}

/// The groups that arrived but were not returned before the end.
pub fn groups(events: Vec<Event>) -> impl Iterator<Item = Group> {
    events.into_iter().filter_map(|event| match event {
        Event::Group(group) => Some(group),
        _ => None,
    })
}
