//! A camera process that reports other frames than it has copied. This test
//! program starts itself again for that.

use std::{
    env,
    io::{self, Read},
    os::{fd::AsFd, unix::net::UnixStream},
};

use cam_recorder_camera_protocol::{
    CompletedGroup, Frame, FrameFacts, FromCameras, Hello, MessageReader, MonotonicNanos,
    ToCameras, encode, send_all,
};
use cam_recorder_camera_supervisor::{CameraProgram, Failure};
use cam_recorder_config::{CameraReadback, Readback};
use cam_recorder_images::CameraPool;
use cam_recorder_model::CameraName::{Camera1, Camera2, Camera3};

use crate::{
    session::{long_limits, next},
    support::{Bench, pool, request},
};

const CASE: &str = "SYNTHETIC_CASE";

/// Copies an image of camera 1 only.
#[test]
#[ignore = "another test starts this as a camera process"]
fn is_started_as_a_camera_process() {
    let Ok(case) = env::var(CASE) else {
        return;
    };
    let mut socket = UnixStream::from(io::stdin().as_fd().try_clone_to_owned().unwrap());
    let hello = Hello::of_this_process().into_bytes();
    send_all(&socket, &hello).unwrap();
    socket.read_exact(&mut [0; Hello::BYTES]).unwrap();
    let mut reader = MessageReader::new();
    let mut next = || loop {
        let message = reader.read(&socket).unwrap().unwrap();
        if !matches!(message, ToCameras::Alive { .. }) {
            return message;
        }
    };
    assert_eq!(next(), ToCameras::TakePool);
    let pool = CameraPool::receive_from(&socket).unwrap();
    send_all(&socket, &encode(FromCameras::PoolTaken).unwrap()).unwrap();
    let ToCameras::Grants(grants) = next() else {
        panic!("no grants");
    };
    for grant in grants {
        pool.add_grant(grant).unwrap();
    }

    let slot = pool.begin().unwrap();
    for image in slot.images().filter(|image| image.camera() == Camera1) {
        let bytes = vec![0; image.shape().bytes()];
        image.fill(&bytes).unwrap();
    }
    let delivered = Frame::Delivered(FrameFacts {
        number: 1,
        transferred_ns: 1,
        received: MonotonicNanos(1),
        missing_before: 0,
        lost: 0,
    });
    let second = match case.as_str() {
        "delivered" => Some((Camera2, delivered.clone())),
        "missing" => Some((Camera2, Frame::Missing)),
        "unknown" => Some((Camera3, Frame::Missing)),
        _ => None,
    };
    let group = FromCameras::Group(CompletedGroup {
        slot: slot.finish(),
        frames: [(Camera1, delivered)].into_iter().chain(second).collect(),
        pulse_count: None,
        finished: MonotonicNanos::now(),
    });
    send_all(&socket, &encode(group).unwrap()).unwrap();
    // Until the recorder closes the connection.
    while matches!(socket.read(&mut [0; 64]), Ok(1..)) {}
}

#[test]
fn frames_that_do_not_fit_the_images_are_a_wrong_message() {
    let bench = Bench::new();
    let request = request(2);
    let cameras = request.cameras.values().map(|camera| {
        let readback = CameraReadback {
            pixel_format: request.pixel_format,
            settings: camera.settings.clone(),
        };
        (camera.hardware_id.clone(), readback)
    });
    let applied = Readback {
        frame_rate_hz: 200.0,
        pulse_width_us: 20.0,
        cameras: cameras.collect(),
    };
    for (case, fits) in [
        ("missing", true),
        ("delivered", false),
        ("unknown", false),
        ("alone", false),
    ] {
        let program = CameraProgram {
            path: env::current_exe().unwrap(),
            arguments: [
                "--exact",
                "rule_breaker::is_started_as_a_camera_process",
                "--ignored",
                "--nocapture",
            ]
            .map(Into::into)
            .into(),
            environment: vec![(CASE.into(), case.into())],
        };
        let mut supervisor = bench.supervisor(program, long_limits());
        let mut process = supervisor.start().unwrap();
        let layout = request.slot_layout(&applied).unwrap();
        process.hand_over(pool(layout, 2)).unwrap();
        let result = next(&mut process);
        let is_wrong =
            matches!(&result, Err(Failure::WrongMessage(text)) if text.contains("do not fit"));
        assert_eq!(
            (result.is_ok(), is_wrong),
            (fits, !fits),
            "{case}: {result:?}"
        );
    }
}
