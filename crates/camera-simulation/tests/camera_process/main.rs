//! The camera process, seen from the other end of its socket.

mod counts;
mod recorder;
#[path = "../support/mod.rs"]
mod support;

use std::{
    collections::BTreeMap,
    io::Write,
    os::unix::process::ExitStatusExt,
    time::{Duration, Instant},
};

use cam_recorder_camera_process::ENDING_LIMIT;
use cam_recorder_camera_protocol::{
    CameraError, CaptureEnd, Deliveries, ExitReason, Frame, FrameFacts, FromCameras, Hello,
    InputSample, Role, StartCapture, ToCameras, VERSION, encode,
};
use cam_recorder_camera_simulation::{
    BUFFERS, DifferentSetting, FIRST_PULSE_COUNT, Fault, Incident, JITTER_NS, Pace, PlannedFault,
    Script, Setting, Step,
};
use cam_recorder_model::CameraName::{self, Camera1, Camera2, Camera3};
use proptest::prelude::*;

use crate::{
    recorder::{Recorder, accept},
    support::{Bench, QUIET, START, STOP, assert_images, pool, request},
};

fn facts(frame: &Frame) -> FrameFacts {
    match frame {
        Frame::Delivered(facts) => *facts,
        other => panic!("no image but {other:?}"),
    }
}

fn numbers(frames: &BTreeMap<CameraName, Frame>) -> Vec<u64> {
    frames.values().map(|frame| facts(frame).number).collect()
}

/// Stops the capture and returns the groups that were under way.
fn stop(recorder: &mut Recorder) -> (u64, CaptureEnd) {
    recorder.send(ToCameras::Stop(STOP));
    let mut groups = 0;
    loop {
        match recorder.next() {
            FromCameras::Group(_) => groups += 1,
            FromCameras::Started(Ok(_)) => {}
            FromCameras::Stopped(Ok(end)) => return (groups, end),
            other => panic!("unexpected {other:?}"),
        }
    }
}

fn close(mut recorder: Recorder) {
    recorder.send(ToCameras::Close);
    loop {
        match recorder.next() {
            FromCameras::Closed(Some(report)) => {
                assert!(report.outputs_are_safe() && report.released.is_ok());
                break;
            }
            FromCameras::Closed(None) => panic!("the board was used"),
            _ => {}
        }
    }
    assert_eq!(recorder.wait().code(), Some(0));
}

#[test]
fn two_captures_deliver_every_image_and_count_every_pulse() {
    let bench = Bench::new();
    let mut recorder = Recorder::start(bench.script());
    let request = request(3);
    let opened = recorder.open(&request);
    assert_eq!(opened.generator, Camera1);
    let pool = pool(request.slot_layout(&opened.applied).unwrap(), 60);
    recorder.hand_over(&pool);

    let mut pulse = 0;
    for _ in 0..2 {
        recorder.grant(&pool);
        recorder.send(ToCameras::Start(START));
        let mut received = 0;
        let mut times = Vec::new();
        for number in 1..=40 {
            pulse += 1;
            received += 1;
            let (group, images) = recorder.group(&pool);
            assert_eq!(numbers(&group.frames), [number; 3]);
            // The generator may be ahead of the images.
            let counted = group.pulse_count.unwrap().wrapping_sub(FIRST_PULSE_COUNT) as u16;
            assert!(u64::from(counted) >= pulse, "{counted}");
            assert_images(
                &images,
                &images.cameras().iter().map(|&c| (c, pulse)).collect(),
            );
            times.push(facts(&group.frames[&Camera2]).transferred_ns);
        }
        let on_time = |a: &u64, b: &u64| (b - a).abs_diff(5_000_000) <= 2 * JITTER_NS;
        assert!(times.is_sorted_by(on_time), "{times:?}");

        let (rest, end) = stop(&mut recorder);
        (pulse, received) = (pulse + rest, received + rest);
        assert!(end.boundaries.settled());
        assert!(end.lost.values().all(|&lost| lost == 0));
        let count = Deliveries {
            received,
            queued: 0,
        };
        let later = end.boundaries.later;
        assert!(later.cameras.values().all(|&camera| camera == count));
        // The counter has wrapped.
        assert_eq!(later.pulse_count, (FIRST_PULSE_COUNT + pulse) % (1 << 16));
        pool.reclaim_granted();
        recorder.send(ToCameras::ReturnPool);
        assert_eq!(recorder.next(), FromCameras::PoolReturned(Ok(())));
        recorder.hand_over(&pool);
    }
    close(recorder);
    let board = bench.board();
    assert!(!board.pulses_running && !board.acknowledgement_high);
}

#[test]
fn the_facts_show_what_the_script_did_to_the_images() {
    let script = Script {
        incidents: vec![
            Incident::SkippedPulse {
                camera: Camera2,
                pulse: 3,
            },
            Incident::LostImage {
                camera: Camera1,
                pulse: 5,
            },
            Incident::LateImage {
                camera: Camera3,
                pulse: 6,
                by: Duration::from_millis(2),
            },
        ],
        ..Script::default()
    };
    let mut recorder = Recorder::start(script);
    let pool = recorder.default_capture(&request(3));
    let mut groups = Vec::new();
    for _ in 0..7 {
        let (group, images) = recorder.group(&pool);
        let pulse = |camera| {
            let mut mark = [0; 40 * 2];
            images.image(camera).unwrap().copy_rows(0..1, &mut mark);
            u64::from(mark[2])
        };
        let pulses = [Camera1, Camera2, Camera3].map(pulse);
        groups.push((pulses, group.frames));
    }

    // Every camera delivers its next image, whatever pulse it belongs to.
    let pulses: Vec<_> = groups.iter().map(|(pulses, _)| *pulses).collect();
    assert_eq!(
        pulses,
        [
            [1, 1, 1],
            [2, 2, 2],
            [3, 4, 3],
            [4, 5, 4],
            [6, 6, 5],
            [7, 7, 6],
            [8, 8, 7]
        ]
    );
    // Only the lost image shows in the numbers.
    let camera = |camera| {
        groups
            .iter()
            .map(move |(_, frames)| facts(&frames[&camera]))
    };
    assert!(camera(Camera2).map(|facts| facts.number).eq(1..=7));
    let first: Vec<_> = camera(Camera1)
        .map(|facts| (facts.number, facts.missing_before, facts.lost))
        .collect();
    assert_eq!(first[3..6], [(4, 0, 0), (6, 1, 1), (7, 0, 1)]);
    // The skipped pulse shows as a longer interval, and the late image as a
    // longer and a shorter one.
    let intervals = |name| -> Vec<u64> {
        let times: Vec<_> = camera(name).map(|facts| facts.transferred_ns).collect();
        times
            .windows(2)
            .map(|pair| (pair[1] - pair[0] + 500_000) / 1_000_000)
            .collect()
    };
    assert_eq!(intervals(Camera2)[..3], [5, 10, 5]);
    assert_eq!(intervals(Camera3)[3..], [5, 7, 3]);
    close(recorder);
}

#[test]
fn a_silent_camera_ends_the_groups_with_the_images_of_the_others() {
    let script = Script {
        incidents: vec![Incident::Silent {
            camera: Camera1,
            from_pulse: 4,
        }],
        ..Script::default()
    };
    let mut recorder = Recorder::start(script);
    let start = StartCapture {
        group_limit: Duration::from_millis(40),
        ..START
    };
    let pool = recorder.capture(&request(3), 6, start);
    for number in 1..=3 {
        assert_eq!(numbers(&recorder.group(&pool).0.frames), [number; 3]);
    }
    let (group, images) = recorder.group(&pool);
    assert_eq!(group.frames[&Camera1], Frame::Missing);
    assert_images(&images, &[(Camera2, 4), (Camera3, 4)].into());
    let FromCameras::Fault(error) = recorder.next() else {
        panic!("no fault");
    };
    assert_eq!(
        error.to_string(),
        "camera1 delivered no image within 40 ms after the others"
    );
    let (groups, end) = stop(&mut recorder);
    assert_eq!(groups, 0);
    let received = |camera| end.boundaries.later.cameras[&camera].received;
    assert_eq!([Camera1, Camera2, Camera3].map(received), [3, 4, 4]);
    close(recorder);
}

#[test]
fn images_wait_in_the_driver_while_no_slot_is_free() {
    let mut recorder = Recorder::start(Script::default());
    let pool = recorder.capture(&request(2), 1, START);
    let (_, first) = recorder.group(&pool);
    // The only slot is in use now, so no further group can come.
    std::thread::sleep(Duration::from_millis(50));
    let messages = recorder.until_now();
    let started = |message: &_| matches!(message, FromCameras::Started(Ok(_)));
    assert!(messages.iter().all(started), "{messages:?}");
    drop(first);
    let (group, _) = recorder.group(&pool);
    assert_eq!(numbers(&group.frames), [2, 2]);
    assert_eq!(facts(&group.frames[&Camera1]).lost, 0);
}

#[test]
fn a_different_setting_is_reported_or_refused_with_both_values() {
    let different = |value| Script {
        different_settings: vec![DifferentSetting {
            camera: Camera2,
            setting: Setting::ExposureTime,
            value,
        }],
        ..Script::default()
    };
    let mut recorder = Recorder::start(different(301.0005));
    let opened = recorder.open(&request(2));
    let applied = &opened.applied.cameras["synthetic-2"].settings;
    assert_eq!(applied.exposure_time_us, 301.0005);

    let bench = Bench::new();
    let script = Script {
        board: bench.script().board,
        ..different(302.5)
    };
    let mut recorder = Recorder::start(script);
    recorder.send(ToCameras::Open(request(2)));
    let FromCameras::Opened(Err(error)) = recorder.next() else {
        panic!("the setting was accepted");
    };
    assert_eq!(
        error.to_string(),
        "camera2 parameter ExposureTime requested 301 but read back 302.5"
    );
    close(recorder);
    assert!(!bench.board().log.contains(&"pulses on".to_owned()));
}

#[test]
fn requests_at_the_wrong_time_are_refused_and_change_nothing() {
    let mut recorder = Recorder::start(Script::default());
    let refused = |message| match message {
        FromCameras::Opened(Err(CameraError::NotPossibleNow(text)))
        | FromCameras::Started(Err(CameraError::NotPossibleNow(text)))
        | FromCameras::Stopped(Err(CameraError::NotPossibleNow(text)))
        | FromCameras::PoolReturned(Err(CameraError::NotPossibleNow(text)))
        | FromCameras::AcknowledgementRaised(Err(CameraError::NotPossibleNow(text)))
        | FromCameras::AcknowledgementLowered(Err(CameraError::NotPossibleNow(text))) => text,
        other => panic!("unexpected {other:?}"),
    };
    let pulse = |length| ToCameras::PulseAcknowledgement {
        length: Duration::from_secs(length),
    };
    let request = request(2);
    for (message, expected) in [
        (ToCameras::Start(START), "no camera is open"),
        (ToCameras::Stop(STOP), "no camera is open"),
        (pulse(1), "no camera is open"),
    ] {
        recorder.send(message);
        assert_eq!(refused(recorder.next()), expected);
    }
    let opened = recorder.open(&request);
    for (message, expected) in [
        (
            ToCameras::Open(request.clone()),
            "the cameras were opened before",
        ),
        (ToCameras::Start(START), "the recorder sent no image slots"),
        (ToCameras::Stop(STOP), "no capture is running"),
    ] {
        recorder.send(message);
        assert_eq!(refused(recorder.next()), expected);
    }

    let other = support::request(3);
    let other = other.slot_layout(&Recorder::start(Script::default()).open(&other).applied);
    recorder.hand_over(&pool(other.unwrap(), 2));
    recorder.send(ToCameras::Start(START));
    let FromCameras::Started(Err(error)) = recorder.next() else {
        panic!("started with slots for other cameras");
    };
    assert_eq!(
        error.to_string(),
        "the image slots do not fit the applied settings"
    );
    recorder.send(ToCameras::ReturnPool);
    assert_eq!(recorder.next(), FromCameras::PoolReturned(Ok(())));

    let pool = pool(request.slot_layout(&opened.applied).unwrap(), 4);
    recorder.hand_over(&pool);
    recorder.send(ToCameras::Start(START));
    assert!(matches!(recorder.next(), FromCameras::Started(Ok(_))));
    recorder.send(ToCameras::ReturnPool);
    assert_eq!(refused(recorder.next()), "a capture is running");
    recorder.send(ToCameras::Start(START));
    assert_eq!(refused(recorder.next()), "a capture is running already");

    recorder.send(pulse(100));
    let raised = recorder.next();
    assert!(matches!(raised, FromCameras::AcknowledgementRaised(Ok(_))));
    recorder.send(pulse(1));
    assert_eq!(
        refused(recorder.next()),
        "the acknowledgement is still high from an earlier pulse"
    );
    recorder.send(ToCameras::LowerAcknowledgement);
    let lowered = recorder.next();
    assert!(matches!(
        lowered,
        FromCameras::AcknowledgementLowered(Ok(_))
    ));

    assert_eq!(numbers(&recorder.group(&pool).0.frames), [1, 1]);
    close(recorder);
}

#[test]
fn an_acknowledgement_pulse_ends_by_itself_after_its_length() {
    let bench = Bench::new();
    let mut recorder = Recorder::start(bench.script());
    recorder.open(&request(2));
    let length = Duration::from_millis(30);
    recorder.send(ToCameras::PulseAcknowledgement { length });
    let FromCameras::AcknowledgementRaised(Ok(raised)) = recorder.next() else {
        panic!("not raised");
    };
    let FromCameras::AcknowledgementLowered(Ok(lowered)) = recorder.next() else {
        panic!("not lowered");
    };
    assert!(raised.started <= raised.completed);
    assert!(lowered.started.since(raised.completed) >= length);
    assert!(!bench.board().acknowledgement_high);
}

#[test]
fn a_failed_acknowledgement_is_lowered_nevertheless() {
    let script = Script {
        faults: vec![PlannedFault::new(
            Step::RaiseAcknowledgement,
            Fault::Fail("the output stays".to_owned()),
        )],
        ..Script::default()
    };
    let mut recorder = Recorder::start(script);
    recorder.open(&request(2));
    let length = Duration::from_secs(1000);
    recorder.send(ToCameras::PulseAcknowledgement { length });
    let failed = CameraError::Failed("the output stays".to_owned());
    assert_eq!(
        recorder.next(),
        FromCameras::AcknowledgementRaised(Err(failed))
    );
    let lowered = recorder.next();
    assert!(matches!(
        lowered,
        FromCameras::AcknowledgementLowered(Ok(_))
    ));
}

/// The order of the messages proves it, so this does not depend on the time.
#[test]
fn a_slow_answer_does_not_hold_up_groups() {
    let script = Script {
        faults: vec![PlannedFault::new(
            Step::RaiseAcknowledgement,
            Fault::Slow(Duration::from_millis(300)),
        )],
        ..Script::default()
    };
    let mut recorder = Recorder::start(script);
    let pool = recorder.default_capture(&request(4));
    recorder.group(&pool);
    recorder.send(ToCameras::PulseAcknowledgement { length: QUIET });
    let mut groups = 0;
    loop {
        match recorder.next() {
            FromCameras::Group(group) => {
                groups += 1;
                drop(accept(&pool, group));
                recorder.grant(&pool);
            }
            FromCameras::AcknowledgementRaised(Ok(_)) => break,
            FromCameras::Started(Ok(_)) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    // Far more than the slots and what was on its way before the request.
    assert!(groups > 20, "{groups}");
}

#[test]
fn the_front_input_arrives_in_order_with_its_edges() {
    let ms = Duration::from_millis;
    let script = Script {
        front_input: vec![(ms(20), true), (ms(40), false), (ms(60), true)],
        ..Script::default()
    };
    let mut recorder = Recorder::start(script);
    let start = StartCapture {
        watch_front_input: true,
        ..START
    };
    let _pool = recorder.capture(&request(2), 1, start);
    let mut samples = Vec::new();
    let edges = |samples: &[InputSample]| {
        let changes = samples
            .windows(2)
            .filter(|pair| pair[0].high != pair[1].high);
        changes.map(|pair| pair[1].high).collect::<Vec<_>>()
    };
    while edges(&samples).len() < 3 {
        if let FromCameras::Input(next) = recorder.next() {
            samples.extend(next);
        }
    }
    assert!(!samples[0].high);
    assert_eq!(edges(&samples), [true, false, true]);
    assert!(samples.is_sorted_by_key(|sample| sample.at));
}

#[test]
fn a_front_input_that_cannot_be_read_is_reported() {
    let script = Script {
        faults: vec![PlannedFault::new(
            Step::ReadFrontInput,
            Fault::Fail("no level".to_owned()),
        )],
        ..Script::default()
    };
    let mut recorder = Recorder::start(script);
    let start = StartCapture {
        watch_front_input: true,
        ..START
    };
    let _pool = recorder.capture(&request(2), 1, start);
    let expected = FromCameras::InputFailed(CameraError::Failed("no level".to_owned()));
    while recorder.next() != expected {}
}

#[test]
fn another_version_ends_the_process_before_a_camera_is_opened() {
    let bench = Bench::new();
    for role in [Role::Serve, Role::CleanUp] {
        let mut recorder = Recorder::silent(bench.script(), role);
        let hello = Hello {
            version: VERSION + 1,
            ..Hello::of_this_process()
        };
        recorder.write(&hello.into_bytes());
        // It is refused even if a valid request follows.
        let open = encode(ToCameras::Open(request(2)));
        let _ = recorder.socket.write_all(&open.unwrap());
        let code = recorder.wait().code();
        assert_eq!(code, Some(ExitReason::OtherVersion.code()));
    }
    assert_eq!(bench.board().log, [""; 0]);
}

#[test]
fn a_recorder_that_does_not_read_ends_the_process() {
    let bench = Bench::new();
    let mut recorder = Recorder::start(bench.script());
    recorder.open(&request(2));
    // Nobody reads the answers. Writing fails when the process has ended.
    let request = encode(ToCameras::ReturnPool).unwrap();
    while recorder.socket.write_all(&request).is_ok() {}
    let code = recorder.wait().code();
    assert_eq!(code, Some(ExitReason::RecorderNotReading.code()));
    assert!(!bench.board().acknowledgement_high);
}

const HUNG: &[Step] = &[
    Step::StartAcquisition,
    Step::StartTriggers,
    Step::TakeImage {
        camera: Camera2,
        pulse: 3,
    },
    Step::StopAcquisition,
    Step::Close,
];

/// The other calls still work, as the vendor's library allows.
#[test]
fn a_hanging_call_does_not_keep_the_process_or_its_outputs_alive() {
    let tests = HUNG.iter().map(|&step| {
        std::thread::spawn(move || {
            let bench = Bench::new();
            let mut recorder = Recorder::start(Script {
                faults: vec![PlannedFault::new(step, Fault::Hang)],
                ..bench.script()
            });
            let _pool = recorder.default_capture(&request(2));
            let length = Duration::from_secs(1000);
            recorder.send(ToCameras::PulseAcknowledgement { length });
            bench.wait_for_board("a high acknowledgement", |board| board.acknowledgement_high);
            if matches!(step, Step::StopAcquisition | Step::Close) {
                recorder.send(ToCameras::Close);
            }
            bench.wait_for_board("the call that hangs", |board| board.has_begun(step));

            let begin = Instant::now();
            recorder.die();
            let code = recorder.wait().code();
            assert_eq!(code, Some(ExitReason::Hung.code()), "{step:?}");
            assert!(begin.elapsed() >= ENDING_LIMIT, "{step:?}");
            let board = bench.board();
            assert!(!board.pulses_running, "{step:?}");
            assert!(!board.acknowledgement_high, "{step:?}");
        })
    });
    for test in tests.collect::<Vec<_>>() {
        test.join().unwrap();
    }
}

#[test]
fn a_dead_recorder_leads_to_an_orderly_end() {
    let bench = Bench::new();
    let mut recorder = Recorder::start(Script {
        pace: Pace::RealTime,
        ..bench.script()
    });
    let pool = recorder.default_capture(&request(2));
    recorder.group(&pool);
    let length = Duration::from_secs(1000);
    recorder.send(ToCameras::PulseAcknowledgement { length });
    bench.wait_for_board("a high acknowledgement", |board| board.acknowledgement_high);
    recorder.die();
    let code = recorder.wait().code();
    assert_eq!(code, Some(ExitReason::RecorderGone.code()));
    let board = bench.board();
    assert!(!board.pulses_running && !board.acknowledgement_high);
    assert_eq!(board.log.last().unwrap(), "closed");
}

#[test]
fn lost_images_are_counted_when_nobody_takes_them() {
    let mut recorder = Recorder::start(Script {
        pace: Pace::RealTime,
        ..Script::default()
    });
    let pool = recorder.capture(&request(2), 1, START);
    let (_, held) = recorder.group(&pool);
    std::thread::sleep(Duration::from_millis(5 * (BUFFERS as u64 + 10)));
    drop(held);
    let lost = loop {
        let (group, _) = recorder.group(&pool);
        let facts = facts(&group.frames[&Camera2]);
        if facts.missing_before > 0 {
            break facts;
        }
    };
    assert!(lost.lost >= lost.missing_before);
    assert!(lost.number > BUFFERS as u64);
}

/// Messages of a recorder in any order, with a part of them destroyed.
fn conversation() -> impl Strategy<Value = Vec<u8>> {
    let valid = (0..8_u8).prop_map(|kind| {
        let message = match kind {
            0 => ToCameras::Open(request(2)),
            1 => ToCameras::Start(START),
            2 => ToCameras::Stop(STOP),
            3 => ToCameras::ReturnPool,
            4 => ToCameras::PulseAcknowledgement { length: QUIET },
            5 => ToCameras::LowerAcknowledgement,
            6 => ToCameras::TakePool,
            _ => ToCameras::Grants(vec![]),
        };
        encode(message).unwrap()
    });
    let part = prop_oneof![
        5 => valid,
        1 => prop::collection::vec(any::<u8>(), 1..300),
    ];
    prop::collection::vec(part, 1..12).prop_map(|parts| parts.concat())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 60,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn any_bytes_end_in_an_orderly_way(bytes in conversation()) {
        let bench = Bench::new();
        let mut recorder = Recorder::start(bench.script());
        // The process may end before it has read everything.
        let _ = recorder.socket.write_all(&bytes);
        let _ = recorder.socket.shutdown(std::net::Shutdown::Write);
        let status = recorder.wait();
        prop_assert_eq!(status.signal(), None);
        let expected = [ExitReason::RecorderGone, ExitReason::WrongMessage].map(ExitReason::code);
        prop_assert!(expected.contains(&status.code().unwrap()), "{status:?}");
        let board = bench.board();
        prop_assert!(!board.pulses_running && !board.acknowledgement_high);
    }
}
