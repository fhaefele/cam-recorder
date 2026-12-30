//! Camera processes that break the rules. This test program starts itself again for that.

use std::{
    collections::BTreeMap,
    env,
    io::{self, Read},
    os::{fd::AsFd, unix::net::UnixStream},
    thread,
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{
    BoardFacts, BoundaryReading, CameraError, CaptureEnd, CaptureStart, CompletedGroup,
    CounterReport, ExitReason, Frame, FrameFacts, FromCameras, Hello, MessageReader,
    MonotonicNanos, OpenRequest, Opened, QuietBoundaries, ReleaseReport, ToCameras, encode,
    send_all,
};
use cam_recorder_camera_supervisor::{
    CameraProgram, Event, Exit, Failure, Limits, Operation, Outputs, RequestError,
};
use cam_recorder_config::{CameraReadback, Readback};
use cam_recorder_images::{CameraPool, ReceiveError, SlotLayout};
use cam_recorder_model::CameraName::{Camera1, Camera2, Camera3};

use crate::{
    session::{capture_into, long_limits, next, open},
    support::{Bench, PATIENCE, START, STOP, pool, request},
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
    let take_start = |next: &mut dyn FnMut() -> ToCameras| {
        assert_eq!(next(), ToCameras::TakePool { handover: 1 });
        CameraPool::receive_from(&socket).unwrap();
        send(FromCameras::PoolTaken { handover: 1 });
        assert!(matches!(next(), ToCameras::Grants(_)));
        assert!(matches!(next(), ToCameras::Start(1, _)));
    };
    match case.as_str() {
        "mapping fails during open" => {
            use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

            assert!(matches!(next(), ToCameras::Open(_)));
            assert_eq!(next(), ToCameras::TakePool { handover: 1 });
            // Only this child loses room for the incoming mapping. Leave Open
            // unanswered and report the reader's exit only for a real ENOMEM.
            let original = getrlimit(Resource::As);
            let limit = Rlimit {
                current: Some(0),
                ..original
            };
            setrlimit(Resource::As, limit).unwrap();
            let received = CameraPool::receive_from(&socket);
            setrlimit(Resource::As, original).unwrap();
            let Err(ReceiveError::Io(error)) = received else {
                panic!("expected the mapping to fail");
            };
            assert_eq!(
                error.raw_os_error(),
                Some(rustix::io::Errno::NOMEM.raw_os_error())
            );
            std::process::exit(ExitReason::WrongMessage.code());
        }
        "mapped first" | "opened first" | "wrong mapping" | "refused after mapping" => {
            let ToCameras::Open(request) = next() else {
                panic!("expected Open")
            };
            assert_eq!(next(), ToCameras::TakePool { handover: 1 });
            let _pool = CameraPool::receive_from(&socket).unwrap();
            let cameras = Opened {
                applied: synthetic_readback(&request),
                ..opened()
            };
            if case == "opened first" || case == "wrong mapping" {
                send(FromCameras::Opened(Ok(cameras)));
                let handover = if case == "wrong mapping" { 2 } else { 1 };
                send(FromCameras::PoolTaken { handover });
                if case == "wrong mapping" {
                    return;
                }
            } else {
                send(FromCameras::PoolTaken { handover: 1 });
                if case == "refused after mapping" {
                    send(FromCameras::Opened(Err(
                        cameras.refused(CameraError::failed("rate refused"))
                    )));
                    assert_eq!(next(), ToCameras::Close);
                    send(FromCameras::Closed(Some(safe())));
                    return;
                }
                send(FromCameras::Opened(Ok(cameras)));
            }
            assert!(matches!(next(), ToCameras::Grants(_)));
            assert!(matches!(next(), ToCameras::Start(1, _)));
            send(started(1));
            assert_eq!(next(), ToCameras::Close);
            send(FromCameras::Closed(Some(safe())));
            return;
        }
        "unsolicited survey" | "duplicate survey" | "survey denies the board" | "skips survey" => {
            if case == "unsolicited survey" {
                assert!(matches!(next(), ToCameras::Open(_)));
            } else {
                assert!(matches!(next(), ToCameras::Survey(_)));
            }
            let answer = || FromCameras::Surveyed(Ok(cam_recorder_camera_simulation::inventory()));
            if case != "skips survey" {
                send(answer());
            }
            assert_eq!(next(), ToCameras::Close);
            if case == "duplicate survey" {
                send(answer());
                send(FromCameras::Closed(Some(safe())));
            } else {
                send(FromCameras::Closed(None));
            }
            return;
        }
        "closes unasked and hangs" => {
            assert!(matches!(next(), ToCameras::Open(_)));
            send(FromCameras::Opened(Ok(opened())));
            send(FromCameras::Closed(Some(safe())));
        }
        "refuses final return" | "exits after return" => {
            assert!(matches!(next(), ToCameras::Open(_)));
            send(FromCameras::Opened(Ok(opened())));
            take_start(&mut next);
            send(started(1));
            assert!(matches!(next(), ToCameras::Stop(_)));
            send(stopped());
            send(FromCameras::LinkErrors(1, BTreeMap::new()));
            assert_eq!(next(), ToCameras::ReturnPool);
            assert_eq!(next(), ToCameras::Close);
            let refuses = case == "refuses final return";
            send(FromCameras::PoolReturned {
                handover: Some(1),
                result: if refuses {
                    Err(CameraError::failed("still using the pool"))
                } else {
                    Ok(())
                },
            });
            if refuses {
                send(FromCameras::Closed(Some(safe())));
            }
            return;
        }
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
        "input failed before opening" | "input while start pending" | "start before opening" => {
            assert!(matches!(next(), ToCameras::Open(_)));
            if case != "input failed before opening" {
                take_start(&mut next);
            }
            if case == "start before opening" {
                send(started(1));
            } else {
                let error = CameraError::failed("input unavailable");
                send(FromCameras::InputFailed(1, error));
            }
            send(FromCameras::Opened(Ok(opened())));
        }
        "start after failed open" | "start refused after failed open" => {
            assert!(matches!(next(), ToCameras::Open(_)));
            let refusal = CameraError::failed("board unavailable");
            send(FromCameras::Opened(Err(refusal.into())));
            take_start(&mut next);
            if case == "start refused after failed open" {
                let error = CameraError::NotPossibleNow("cameras not open".into());
                send(FromCameras::Started(1, Err(error)));
                assert_eq!(next(), ToCameras::Close);
                send(FromCameras::Closed(None));
            } else {
                send(started(1));
                send(FromCameras::Closed(Some(safe())));
            }
            return;
        }
        "fault after missing cameras" => {
            assert!(matches!(next(), ToCameras::Open(_)));
            send(FromCameras::Opened(Err(CameraError::CamerasMissing {
                missing: vec!["synthetic".into()],
            }
            .into())));
            assert_eq!(next(), ToCameras::Close);
            let error = CameraError::failed("capture failed");
            send(FromCameras::Fault(1, error.into()));
            send(FromCameras::Closed(Some(safe())));
            return;
        }
        "refuses then denies the board"
        | "differs then denies the board"
        | "missing then denies the board" => {
            assert!(matches!(next(), ToCameras::Open(_)));
            let refusal = match case.as_str() {
                "refuses then denies the board" => {
                    opened().refused(CameraError::failed("rate refused"))
                }
                "missing then denies the board" => CameraError::CamerasMissing {
                    missing: vec!["synthetic-2".into()],
                }
                .into(),
                _ => CameraError::SettingDiffers {
                    camera: Some(Camera1),
                    setting: "Width".into(),
                    requested: "120".into(),
                    actual: "124".into(),
                }
                .into(),
            };
            send(FromCameras::Opened(Err(refusal)));
            send(FromCameras::Closed(None));
            return;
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
            assert!(matches!(next(), ToCameras::Open(_)));
            send(FromCameras::Opened(Ok(opened())));
            assert_eq!(next(), ToCameras::TakePool { handover: 1 });
            send_frames(&socket, next, frames);
        }
    }
    // Until the recorder closes the connection.
    while matches!(socket.read(&mut [0; 64]), Ok(1..)) {}
}

fn opened() -> Opened {
    let synthetic = || "synthetic".to_owned();
    Opened {
        board_hz: None,
        board: BoardFacts {
            serial: synthetic(),
            model: synthetic(),
            applet: synthetic(),
            sdk_version: synthetic(),
        },
        applied: Readback {
            frame_rate_hz: 200.0,
            pulse_width_us: 20.0,
            cameras: BTreeMap::new(),
        },
        cameras: BTreeMap::new(),
        generator: Camera1,
        warnings: vec![],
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

    if case != "before a start" {
        assert!(matches!(next(), ToCameras::Start(1, _)));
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
        waited: Duration::ZERO,
        missing_before: 0,
        lost: 0,
    });
    let second = match case {
        "delivered" => Some((Camera2, delivered.clone())),
        "missing"
        | "before a start"
        | "after the stop"
        | "group after fault"
        | "before the second answer"
        | "after the second answer" => Some((Camera2, Frame::Missing)),
        "unknown" => Some((Camera3, Frame::Missing)),
        _ => None,
    };
    let group = FromCameras::Group(
        1,
        CompletedGroup {
            slot: slot.finish(),
            frames: [(Camera1, delivered)].into_iter().chain(second).collect(),
            slot_ns: 0,
            copy_ns: 0,
            finished: MonotonicNanos::now(),
        },
    );
    let restart = matches!(
        case,
        "before the second answer" | "after the second answer" | "old counters"
    );
    let after_fault = matches!(case, "group after fault" | "boundary after fault");
    if case == "after the stop" || restart || after_fault {
        let send = |message| send_all(socket, &encode(message).unwrap()).unwrap();
        send(started(1));
        if after_fault {
            assert_eq!(
                next(),
                ToCameras::FindBoundary {
                    capture: 1,
                    request: 7
                }
            );
            assert!(matches!(next(), ToCameras::Start(2, _)));
            send(FromCameras::Fault(
                1,
                CameraError::failed("delivery stopped").into(),
            ));
            if case == "group after fault" {
                return send(group);
            }
            send(FromCameras::Started(
                2,
                Err(CameraError::NotPossibleNow("still running".into())),
            ));
            return send(FromCameras::BoundaryFound {
                capture: 1,
                request: 7,
            });
        }
        assert!(matches!(next(), ToCameras::Stop(_)));
        send(stopped());
        if restart {
            // The grant is still valid, but the image was taken during capture 1.
            assert!(matches!(next(), ToCameras::Start(2, _)));
        }
        // Late link errors of the first capture are legitimate even after that request.
        send(FromCameras::LinkErrors(1, BTreeMap::new()));
        if case == "after the second answer" {
            send(started(2));
        }
        if case == "old counters" {
            return send(FromCameras::Counters(
                1,
                CounterReport {
                    at: MonotonicNanos::now(),
                    cameras: BTreeMap::new(),
                },
            ));
        }
    }
    send_all(socket, &encode(group).unwrap()).unwrap();
}

fn stopped() -> FromCameras {
    FromCameras::Stopped(
        1,
        Ok(CaptureEnd {
            triggers_stopped: Ok(()),
            boundaries: boundaries(),
            lost: BTreeMap::new(),
            has_last_counters: true,
            acquisition_stopped: Ok(()),
        }),
    )
}

fn started(id: u64) -> FromCameras {
    FromCameras::Started(
        id,
        Ok(CaptureStart {
            boundaries: boundaries(),
            has_first_images: true,
        }),
    )
}

fn boundaries() -> QuietBoundaries {
    let later = BoundaryReading {
        pulse_count: Ok(7),
        cameras: BTreeMap::new(),
    };
    QuietBoundaries {
        earlier: Some(later.clone()),
        later,
        is_complete: true,
        is_none_on_its_way: true,
    }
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
fn preparing_a_pool_requires_both_replies_and_explicit_acceptance_before_grants() {
    for (case, waiting) in [
        ("mapped first", Operation::Open),
        ("opened first", Operation::TakePool),
    ] {
        let bench = Bench::new();
        let mut supervisor = bench.supervisor(rule_breaker(case), limits());
        let mut process = supervisor.start().unwrap();
        process.open(request(2)).unwrap();
        process.prepare_pool(pool(layout(), 3)).unwrap();
        assert!(process.hand_over(pool(layout(), 2)).is_err());
        for reply in 0..2 {
            let event = process.next(Instant::now() + PATIENCE).unwrap();
            if (case == "mapped first") == (reply == 0) {
                assert!(event.is_none());
                assert_eq!(process.prepared_pool().unwrap().usage().granted, 0);
            } else {
                assert!(matches!(event, Some(Event::Opened(Ok(_)))));
            }
            assert!(process.pool().is_none());
            assert_eq!(process.start_capture(START), Err(RequestError::NoPool));
            if reply == 0 {
                assert_eq!(
                    process.accept_pool(),
                    Err(RequestError::NotAnsweredYet(waiting))
                );
            }
        }
        assert!(process.next(Instant::now()).unwrap().is_none());
        assert_eq!(process.prepared_pool().unwrap().usage().granted, 0);
        process.accept_pool().unwrap();
        process.start_capture(START).unwrap();
        assert_eq!(process.pool().unwrap().usage().granted, 3);
        assert!(matches!(next(&mut process).unwrap(), Event::Started(Ok(_))));
        let end = process.finish();
        assert_eq!((end.failure, end.outputs), (None, Outputs::Safe));
        assert_eq!(end.pool.unwrap().usage().free, 3);
    }
}

#[test]
fn preparing_a_pool_keeps_a_refusal_and_its_readback_without_granting_slots() {
    let bench = Bench::new();
    let mut supervisor = bench.supervisor(rule_breaker("refused after mapping"), limits());
    let mut process = supervisor.start().unwrap();
    process.open(request(2)).unwrap();
    process.prepare_pool(pool(layout(), 3)).unwrap();
    assert!(process.next(Instant::now() + PATIENCE).unwrap().is_none());
    assert!(matches!(next(&mut process).unwrap(), Event::Opened(Err(_))));
    assert!(process.refusal().unwrap().readback.is_some());
    assert!(process.accept_pool().is_err());
    assert_eq!(process.start_capture(START), Err(RequestError::NoPool));
    let end = process.finish();
    assert_eq!((end.failure, end.outputs), (None, Outputs::Safe));
    assert_eq!(end.pool.unwrap().usage().free, 3);
}

#[test]
fn preparing_a_pool_recovers_all_slots_when_mapping_fails_during_open() {
    let bench = Bench::new();
    let mut supervisor = bench.supervisor(rule_breaker("mapping fails during open"), limits());
    let mut process = supervisor.start().unwrap();
    process.open(request(2)).unwrap();
    process.prepare_pool(pool(layout(), 3)).unwrap();
    assert_eq!(process.start_capture(START), Err(RequestError::NoPool));
    assert_eq!(next(&mut process).unwrap_err(), Failure::Ended);
    assert!(process.opened().is_none() && process.refusal().is_none());
    assert!(process.prepared_pool().is_none() && process.pool().is_none());
    assert_eq!(process.accept_pool(), Err(RequestError::NoPool));
    assert_eq!(process.start_capture(START), Err(RequestError::NoPool));

    let end = process.finish();
    assert_eq!(end.exit, Exit::Reason(ExitReason::WrongMessage));
    assert_eq!(end.failure, Some(Failure::Ended));
    assert!(end.events.is_empty() && end.release.is_none());
    let usage = end.pool.unwrap().usage();
    assert_eq!((usage.free, usage.granted, usage.retained), (3, 0, 0));
    assert_eq!(end.outputs, Outputs::Unknown);
    let cleanup = supervisor.settle().unwrap();
    assert_eq!(cleanup.launch.as_ref(), Some(&end.launch));
    assert!(!cleanup.is_complete());
}

#[test]
fn preparing_a_pool_rejects_confirmation_of_another_mapping() {
    let bench = Bench::new();
    let mut supervisor = bench.supervisor(rule_breaker("wrong mapping"), limits());
    let mut process = supervisor.start().unwrap();
    process.open(request(2)).unwrap();
    process.prepare_pool(pool(layout(), 3)).unwrap();
    assert!(matches!(next(&mut process).unwrap(), Event::Opened(Ok(_))));
    assert!(matches!(next(&mut process), Err(Failure::WrongMessage(_))));
    assert!(process.accept_pool().is_err());
    assert_eq!(process.start_capture(START), Err(RequestError::NoPool));
    let end = process.finish();
    assert_eq!(end.outputs, Outputs::Unknown);
    assert_eq!(end.pool.unwrap().usage().free, 3);
    assert!(supervisor.settle().is_some());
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
        open(&mut process, &request(2)).unwrap();
        capture_into(&mut process, pool(layout(), 2), START);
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

/// The recorder would take it for one of the next capture.
#[test]
fn a_group_outside_of_a_capture_is_a_wrong_message() {
    let bench = Bench::new();
    for case in [
        "before a start",
        "after the stop",
        "before the second answer",
        "after the second answer",
        "old counters",
    ] {
        let mut supervisor = bench.supervisor(rule_breaker(case), limits());
        let mut process = supervisor.start().unwrap();
        open(&mut process, &request(2)).unwrap();
        process.hand_over(pool(layout(), 2)).unwrap();
        if case != "before a start" {
            process.start_capture(START).unwrap();
            let started = next(&mut process).unwrap();
            assert!(matches!(started, Event::Started(Ok(_))));
            process.stop_capture(STOP).unwrap();
            let stopped = next(&mut process).unwrap();
            assert!(matches!(stopped, Event::Stopped(Ok(_))));
            if case == "after the stop" {
                // The group arrives before the next request.
                thread::sleep(Duration::from_millis(300));
            }
            process.start_capture(START).unwrap();
            let links = process
                .next(Instant::now() + Duration::from_secs(5))
                .unwrap();
            assert!(
                matches!(links, Some(Event::LinkErrors(_))),
                "{case}: {links:?}"
            );
            if case == "after the second answer" {
                assert!(matches!(next(&mut process), Ok(Event::Started(Ok(_)))));
            }
        }
        let result = next(&mut process);
        let is_wrong =
            matches!(&result, Err(Failure::WrongMessage(text)) if text.contains("outside"));
        assert!(is_wrong, "{case}: {result:?}");
        let end = process.finish();
        assert_eq!(end.outputs, Outputs::Unknown);
        assert!(end.events.is_empty());
        assert_eq!(end.pool.unwrap().usage().free, 2);
    }
}

/// A pending or refused second start cannot revive the first delivery thread.
#[test]
fn a_fault_ends_both_groups_and_boundary_answers() {
    let bench = Bench::new();
    for case in ["group after fault", "boundary after fault"] {
        let mut supervisor = bench.supervisor(rule_breaker(case), limits());
        let mut process = supervisor.start().unwrap();
        open(&mut process, &request(2)).unwrap();
        capture_into(&mut process, pool(layout(), 2), START);
        assert!(matches!(next(&mut process), Ok(Event::Started(Ok(_)))));
        process.find_boundary(7).unwrap();
        process.start_capture(START).unwrap();
        assert!(matches!(next(&mut process), Ok(Event::Fault(_))));
        if case == "boundary after fault" {
            assert!(matches!(next(&mut process), Ok(Event::Started(Err(_)))));
        }
        let result = next(&mut process);
        assert!(
            matches!(result, Err(Failure::WrongMessage(_))),
            "{case}: {result:?}"
        );
        let end = process.finish();
        assert_eq!(end.outputs, Outputs::Unknown);
        assert!(end.events.is_empty());
        assert_eq!(end.pool.unwrap().usage().free, 2);
    }
}

#[test]
fn retiring_the_image_pool_requires_separate_proof_of_board_release() {
    for case in ["refuses final return", "exits after return"] {
        let bench = Bench::new();
        let mut supervisor = bench.supervisor(rule_breaker(case), limits());
        let mut process = supervisor.start().unwrap();
        open(&mut process, &request(2)).unwrap();
        capture_into(&mut process, pool(layout(), 2), START);
        assert!(matches!(next(&mut process), Ok(Event::Started(Ok(_)))));
        process.stop_capture(STOP).unwrap();
        assert!(matches!(next(&mut process), Ok(Event::Stopped(Ok(_)))));
        let end = process.finish_retiring_pool();
        assert!(matches!(end.events.first(), Some(Event::LinkErrors(_))));
        if case == "refuses final return" {
            assert!(matches!(
                end.events.last(),
                Some(Event::PoolReturned(Err(_)))
            ));
            assert_eq!(end.pool.unwrap().usage().free, 2);
            assert_eq!(end.outputs, Outputs::Safe);
            assert!(supervisor.settle().is_none());
        } else {
            assert!(end.pool.is_none());
            assert!(end.failure.is_some());
            assert_eq!(end.outputs, Outputs::Unknown);
            assert!(supervisor.settle().is_some());
        }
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

/// Nothing else would tell the recorder, because it expects no answer.
#[test]
fn a_process_that_closes_unasked_is_a_failure_although_it_goes_on() {
    let bench = Bench::new();
    let limits = Limits {
        exit: Duration::from_millis(100),
        ..limits()
    };
    let mut supervisor = bench.supervisor(rule_breaker("closes unasked and hangs"), limits);
    let mut process = supervisor.start().unwrap();
    process.open(request(2)).unwrap();
    let opened = next(&mut process).unwrap();
    assert!(matches!(opened, Event::Opened(Ok(_))));
    let result = process.next(Instant::now() + Duration::from_secs(5));
    assert_eq!(result.unwrap_err(), Failure::Ended);
    let end = process.finish();
    assert_eq!(end.exit, Exit::Signal(9));
    assert_eq!(end.outputs, Outputs::Safe);
}

#[test]
fn capture_reports_require_a_successful_open_even_while_closing() {
    let bench = Bench::new();
    for case in [
        "input failed before opening",
        "input while start pending",
        "fault after missing cameras",
    ] {
        let mut supervisor = bench.supervisor(rule_breaker(case), limits());
        let mut process = supervisor.start().unwrap();
        process.open(request(2)).unwrap();
        if case == "input while start pending" {
            // A valid capture ID alone does not permit reports during open.
            process.hand_over(pool(layout(), 2)).unwrap();
            process.start_capture(START).unwrap();
        }
        let reply = next(&mut process);
        if case != "fault after missing cameras" {
            assert!(matches!(reply, Err(Failure::WrongMessage(_))), "{reply:?}");
            assert!(matches!(next(&mut process), Err(Failure::WrongMessage(_))));
        } else {
            assert!(matches!(
                reply,
                Ok(Event::Opened(Err(CameraError::CamerasMissing { .. })))
            ));
        }
        let end = process.finish();
        assert!(
            matches!(end.failure, Some(Failure::WrongMessage(_))),
            "{case}"
        );
        assert_eq!(end.outputs, Outputs::Unknown);
        assert!(end.release.is_none());
        assert!(supervisor.settle().is_some());
    }
}

#[test]
fn a_pipelined_start_can_only_succeed_after_the_cameras_opened() {
    let bench = Bench::new();
    for case in [
        "start before opening",
        "start after failed open",
        "start refused after failed open",
    ] {
        let mut supervisor = bench.supervisor(rule_breaker(case), limits());
        let mut process = supervisor.start().unwrap();
        process.open(request(2)).unwrap();
        capture_into(&mut process, pool(layout(), 2), START);
        if case != "start before opening" {
            assert!(matches!(next(&mut process), Ok(Event::Opened(Err(_)))));
        }
        let reply = next(&mut process);
        let end = process.finish();
        assert_eq!(end.pool.unwrap().usage().free, 2);
        if case == "start refused after failed open" {
            assert!(
                matches!(
                    reply,
                    Ok(Event::Started(Err(CameraError::NotPossibleNow(_))))
                ),
                "{reply:?}"
            );
            assert!(end.failure.is_none());
            assert_eq!(end.outputs, Outputs::Untouched);
            assert!(supervisor.settle().is_none());
        } else {
            assert!(
                matches!(reply, Err(Failure::WrongMessage(_))),
                "{case}: {reply:?}"
            );
            assert!(matches!(end.failure, Some(Failure::WrongMessage(_))));
            assert_eq!(end.outputs, Outputs::Unknown);
            assert!(end.release.is_none());
            assert_eq!(
                supervisor.settle().unwrap().launch.as_ref(),
                Some(&end.launch)
            );
        }
    }
}

/// None of the reports counts then.
#[test]
fn a_wrong_survey_reply_or_a_missing_release_invalidates_the_board_state() {
    for case in [
        "unsolicited survey",
        "duplicate survey",
        "survey denies the board",
        "skips survey",
    ] {
        let bench = Bench::new();
        let mut supervisor = bench.supervisor(rule_breaker(case), limits());
        let mut process = supervisor.start().unwrap();
        if case == "unsolicited survey" {
            process.open(request(2)).unwrap();
        } else {
            process.survey(request(2)).unwrap();
        }
        // Drain even if the answer and release arrive together.
        let end = process.finish();
        assert!(
            matches!(end.failure, Some(Failure::WrongMessage(_))),
            "{case}"
        );
        assert_eq!(end.outputs, Outputs::Unknown, "{case}");
        assert!(end.release.is_none());
        assert!(supervisor.settle().is_some());
    }
}

#[test]
fn contradictory_last_messages_leave_the_outputs_unknown() {
    let bench = Bench::new();
    for (case, outputs) in [
        ("closes once", Outputs::Safe),
        ("closes twice", Outputs::Unknown),
        ("closes and goes on", Outputs::Unknown),
        ("denies the board", Outputs::Unknown),
        ("refuses then denies the board", Outputs::Unknown),
        ("differs then denies the board", Outputs::Unknown),
        ("missing then denies the board", Outputs::Unknown),
    ] {
        let mut supervisor = bench.supervisor(rule_breaker(case), limits());
        let mut process = supervisor.start().unwrap();
        process.open(request(2)).unwrap();
        let opened = next(&mut process).unwrap();
        if case.ends_with("then denies the board") {
            assert!(matches!(opened, Event::Opened(Err(_))));
            assert_eq!(
                process.refusal().unwrap().readback.is_some(),
                case == "refuses then denies the board"
            );
        } else {
            assert!(matches!(opened, Event::Opened(Ok(_))));
        }
        // Observe an unsolicited close before finish drains the rest.
        let first = process.next(Instant::now() + Duration::from_secs(5));
        assert!(first.is_err(), "{case}");
        let end = process.finish();
        assert_eq!(
            matches!(end.failure, Some(Failure::WrongMessage(_))),
            outputs == Outputs::Unknown,
            "{case}: {:?}",
            end.failure
        );
        assert_eq!(end.outputs, outputs, "{case}");
        assert_eq!(end.release.is_some(), outputs == Outputs::Safe);
        assert_eq!(supervisor.settle().is_some(), outputs == Outputs::Unknown);
    }
}
