//! Camera processes that break the rules. This test program starts itself again for that.

use std::{
    collections::BTreeMap,
    env,
    io::{self, Read},
    os::{fd::AsFd, unix::net::UnixStream},
    thread,
    time::Duration,
};

use cam_recorder_camera_protocol::{
    CameraError, CompletedGroup, Frame, FrameFacts, FromCameras, Hello, MessageReader,
    MonotonicNanos, OpenRequest, Opened, ReleaseReport, ToCameras, encode, send_all,
};
use cam_recorder_camera_supervisor::{CameraProgram, Event, Failure, Limits, Outputs};
use cam_recorder_config::{CameraReadback, Readback};
use cam_recorder_images::{CameraPool, SlotLayout};
use cam_recorder_model::CameraName::{Camera1, Camera2, Camera3};

use crate::{
    session::{long_limits, next},
    support::{Bench, pool, request},
};

const CASE: &str = "SYNTHETIC_CASE";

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
    let send = |message| send_all(&socket, &encode(message).unwrap()).unwrap();
    match case.as_str() {
        "pool returned twice" => {
            assert_eq!(next(), ToCameras::TakePool { handover: 1 });
            CameraPool::receive_from(&socket).unwrap();
            send(FromCameras::PoolTaken { handover: 1 });
            assert_eq!(next(), ToCameras::ReturnPool);
            let returned = || FromCameras::PoolReturned {
                handover: Some(1),
                result: Ok(()),
            };
            send(returned());
            send(returned());
        }
        "earlier pool returned late" => {
            for handover in 1..=2 {
                assert_eq!(next(), ToCameras::TakePool { handover });
                CameraPool::receive_from(&socket).unwrap();
                send(FromCameras::PoolTaken { handover });
                assert_eq!(next(), ToCameras::ReturnPool);
                send(FromCameras::PoolReturned {
                    handover: Some(1),
                    result: Ok(()),
                });
            }
        }
        "denies the board" => {
            assert!(matches!(next(), ToCameras::Open(_)));
            send(FromCameras::Opened(Ok(opened())));
            send(FromCameras::Closed(None));
            return;
        }
        "closes twice" => {
            assert!(matches!(next(), ToCameras::Open(_)));
            send(FromCameras::Opened(Ok(opened())));
            let error = CameraError::Failed("still high".to_owned());
            send(FromCameras::Closed(Some(ReleaseReport {
                acknowledgement_low: Err(error),
                ..safe()
            })));
            send(FromCameras::Closed(Some(safe())));
            return;
        }
        "closes once" | "closes and goes on" => {
            assert!(matches!(next(), ToCameras::Open(_)));
            send(FromCameras::Opened(Ok(opened())));
            send(FromCameras::Closed(Some(safe())));
            if case == "closes and goes on" {
                // The first byte of another message.
                send_all(&socket, &[1]).unwrap();
            }
            return;
        }
        frames => {
            assert_eq!(next(), ToCameras::TakePool { handover: 1 });
            send_frames(&socket, next, frames);
        }
    }
    // Until the recorder closes the connection.
    while matches!(socket.read(&mut [0; 64]), Ok(1..)) {}
}

fn opened() -> Opened {
    Opened {
        applied: Readback {
            frame_rate_hz: 200.0,
            pulse_width_us: 20.0,
            cameras: BTreeMap::new(),
        },
        cameras: BTreeMap::new(),
        generator: Camera1,
    }
}

fn safe() -> ReleaseReport {
    ReleaseReport {
        triggers_stopped: Ok(()),
        acknowledgement_low: Ok(()),
        released: Ok(()),
    }
}

/// Copies an image of camera 1 only.
fn send_frames(socket: &UnixStream, mut next: impl FnMut() -> ToCameras, case: &str) {
    let pool = CameraPool::receive_from(socket).unwrap();
    send_all(
        socket,
        &encode(FromCameras::PoolTaken { handover: 1 }).unwrap(),
    )
    .unwrap();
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
    let second = match case {
        "delivered" => Some((Camera2, delivered.clone())),
        "missing" => Some((Camera2, Frame::Missing)),
        "unknown" => Some((Camera3, Frame::Missing)),
        _ => None,
    };
    let group = FromCameras::Group(CompletedGroup {
        slot: slot.finish(),
        frames: [(Camera1, delivered)].into_iter().chain(second).collect(),
        finished: MonotonicNanos::now(),
    });
    send_all(socket, &encode(group).unwrap()).unwrap();
}

/// As if the cameras had taken all settings.
fn synthetic_readback(request: &OpenRequest) -> Readback {
    let cameras = request.cameras.values().map(|camera| {
        let readback = CameraReadback {
            pixel_format: request.pixel_format,
            settings: camera.settings.clone(),
        };
        (camera.hardware_id.clone(), readback)
    });
    Readback {
        frame_rate_hz: 200.0,
        pulse_width_us: 20.0,
        cameras: cameras.collect(),
    }
}

/// The slots for two cameras.
fn layout() -> SlotLayout {
    let request = request(2);
    let applied = synthetic_readback(&request);
    request.slot_layout(&applied).unwrap()
}

/// This program does no cleanup, so waiting for it is of no use.
fn limits() -> Limits {
    Limits {
        clean_up: Duration::from_millis(100),
        ..long_limits()
    }
}

fn rule_breaker(case: &str) -> CameraProgram {
    CameraProgram {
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
    }
}

#[test]
fn frames_that_do_not_fit_the_images_are_a_wrong_message() {
    let bench = Bench::new();
    for (case, fits) in [
        ("missing", true),
        ("delivered", false),
        ("unknown", false),
        ("alone", false),
    ] {
        let mut supervisor = bench.supervisor(rule_breaker(case), limits());
        let mut process = supervisor.start().unwrap();
        process.hand_over(pool(layout(), 2)).unwrap();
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

/// It would hand out slots that the process can still write to.
#[test]
fn an_answer_from_before_a_request_returns_no_other_pool() {
    let bench = Bench::new();
    // The second answer for the first pool arrives before the second pool, or when that one
    // is asked back.
    for case in ["pool returned twice", "earlier pool returned late"] {
        let mut supervisor = bench.supervisor(rule_breaker(case), limits());
        let mut process = supervisor.start().unwrap();
        process.hand_over(pool(layout(), 2)).unwrap();
        process.request_pool().unwrap();
        let returned = next(&mut process).unwrap();
        assert!(matches!(returned, Event::PoolReturned(Ok(_))));
        thread::sleep(Duration::from_millis(300));
        process.hand_over(pool(layout(), 3)).unwrap();
        process.request_pool().unwrap();
        let result = next(&mut process);
        assert!(
            matches!(result, Err(Failure::WrongMessage(_))),
            "{case}: {result:?}"
        );
        // The process has ended, so nobody writes to it any more.
        assert_eq!(process.finish().pool.unwrap().usage().free, 3);
    }
}

/// None of the reports counts then.
#[test]
fn contradictory_last_messages_leave_the_outputs_unknown() {
    let bench = Bench::new();
    for (case, outputs) in [
        ("closes once", Outputs::Safe),
        ("closes twice", Outputs::Unknown),
        ("closes and goes on", Outputs::Unknown),
        ("denies the board", Outputs::Unknown),
    ] {
        let mut supervisor = bench.supervisor(rule_breaker(case), limits());
        let mut process = supervisor.start().unwrap();
        process.open(request(2)).unwrap();
        let opened = next(&mut process).unwrap();
        assert!(matches!(opened, Event::Opened(Ok(_))));
        let end = process.finish();
        assert_eq!(end.outputs, outputs, "{case}");
        assert_eq!(end.release.is_some(), outputs == Outputs::Safe);
        assert_eq!(supervisor.settle().is_some(), outputs == Outputs::Unknown);
    }
}
