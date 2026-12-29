//! The camera process, seen from the other end of its socket.

mod accounting;
mod counts;
mod ending;
mod outputs;
mod recorder;
mod session_facts;
#[path = "../support/mod.rs"]
mod support;

use std::{collections::BTreeMap, io::Write, os::unix::process::ExitStatusExt, time::Duration};

use cam_recorder_camera_protocol::{
    CameraError, CaptureEnd, Deliveries, ExitReason, Frame, FrameFacts, FromCameras, Hello,
    InputSample, MonotonicNanos, OpenRefusal, Role, StartCapture, SwitchError, ToCameras, VERSION,
    encode,
};
use cam_recorder_camera_simulation::{
    DifferentSetting, FIRST_PULSE_COUNT, Fault, Incident, JITTER_NS, Pace, PlannedFault, Script,
    Setting, Step,
};
use cam_recorder_images::{ImagePool, ImageShape, SlotLayout};
use cam_recorder_model::{
    CameraName::{self, Camera1, Camera2, Camera3},
    ReadoutRegion,
};
use proptest::prelude::*;
use rustix::process::{Pid, Resource, Rlimit, prlimit};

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
/// Gives every slot back, because an image that waits for one keeps the capture
/// from becoming quiet.
fn stop(recorder: &mut Recorder, pool: &ImagePool) -> (u64, CaptureEnd) {
    recorder.send(ToCameras::Stop(STOP));
    let mut groups = 0;
    loop {
        match recorder.next() {
            FromCameras::Group(_, group) => {
                groups += 1;
                drop(accept(pool, group));
                recorder.grant(pool);
            }
            FromCameras::Started(_, Ok(_)) => {}
            FromCameras::Stopped(_, Ok(end)) => return (groups, end),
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
fn copy_timings_match_the_received_groups_and_wait_for_close() {
    for pace in [Pace::RealTime, Pace::Measured] {
        let bench = Bench::new();
        let script = Script {
            pace,
            ..bench.script()
        };
        let path = bench.path("timings.csv");
        let mut recorder = Recorder::start(script);
        let pool = recorder.default_capture(&request(2));
        let first = recorder.group(&pool).0;
        let (more, _) = stop(&mut recorder, &pool);
        assert!(!path.exists());
        close(recorder);
        if pace == Pace::RealTime {
            assert!(!path.exists());
            continue;
        }
        let csv = std::fs::read_to_string(path).unwrap();
        let mut lines = csv.lines();
        assert!(
            lines
                .next()
                .unwrap()
                .starts_with("capture,slot_request_ns,copy_start_ns,copy_end_ns,")
        );
        let row: Vec<_> = lines.next().unwrap().split(',').collect();
        assert_eq!(row[0], "1");
        let request = row[1].parse::<u64>().unwrap();
        let start = row[2].parse::<u64>().unwrap();
        let end = row[3].parse::<u64>().unwrap();
        assert!(request <= start && start <= end);
        for (camera, offset) in [(Camera1, 4), (Camera2, 7)] {
            let frame = facts(&first.frames[&camera]);
            assert_eq!(row[offset], frame.number.to_string());
            assert_eq!(row[offset + 1], frame.transferred_ns.to_string());
            assert_eq!(row[offset + 2], frame.received.0.to_string());
            assert!(frame.transferred_ns <= frame.received.0 && frame.received.0 <= request);
        }
        assert_eq!(&row[10..], &[""; 6]);
        let footer = lines.next_back().unwrap();
        assert_eq!(lines.count() as u64, more);
        assert_eq!(
            footer,
            format!("# rows={} omitted=0 invalid=0 complete=1", more + 1)
        );
    }
}

#[test]
fn real_time_foreign_pulses_prevent_starting_the_generator() {
    let bench = Bench::new();
    let mut recorder = Recorder::start(Script {
        pace: Pace::RealTime,
        incidents: vec![Incident::ForeignPulses],
        ..bench.script()
    });
    let before = MonotonicNanos::now().0;
    let pool = recorder.default_capture(&request(2));
    let mut received = false;
    let error = loop {
        match recorder.next() {
            FromCameras::Group(_, group) => {
                let (group, images) = accept(&pool, group);
                let first = facts(&group.frames[&Camera1]);
                // At 200 Hz each pulse takes 5 ms, then at least 300 µs for exposure.
                assert!(first.transferred_ns >= before + first.number * 5_000_000 + 300_000);
                assert!(first.transferred_ns <= first.received.0);
                if !received {
                    assert_images(&images, &[(Camera1, 1), (Camera2, 1)].into());
                    received = true;
                }
                drop(images);
                recorder.grant(&pool);
            }
            FromCameras::Started(_, Err(error)) => break error,
            other => panic!("unexpected {other:?}"),
        }
    };
    assert!(received);
    assert_eq!(
        error.to_string(),
        "images or pulses arrive although the generator is stopped"
    );
    close(recorder);
    let board = bench.board();
    assert_eq!(board.calls(Step::StartTriggers), 0);
    assert!(board.is_safe() && board.closed);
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
        recorder.begin_capture(START);
        let mut received = 0;
        let mut times = Vec::new();
        for number in 1..=40 {
            pulse += 1;
            received += 1;
            let (group, images) = recorder.group(&pool);
            assert_eq!(numbers(&group.frames), [number; 3]);
            assert_images(
                &images,
                &images.cameras().iter().map(|&c| (c, pulse)).collect(),
            );
            times.push(facts(&group.frames[&Camera2]).transferred_ns);
        }
        let on_time = |a: &u64, b: &u64| (b - a).abs_diff(5_000_000) <= 2 * JITTER_NS;
        assert!(times.is_sorted_by(on_time), "{times:?}");

        let (rest, end) = stop(&mut recorder, &pool);
        (pulse, received) = (pulse + rest, received + rest);
        assert!(end.boundaries.settled());
        assert!(end.lost.values().all(|lost| *lost == Ok(0)));
        let count = Deliveries {
            received,
            queued: Ok(0),
        };
        let later = end.boundaries.later;
        assert!(later.cameras.values().all(|camera| *camera == count));
        // The counter has wrapped.
        assert_eq!(
            later.pulse_count,
            Ok((FIRST_PULSE_COUNT + pulse) % (1 << 16))
        );
        pool.reclaim_granted();
        recorder.send(ToCameras::ReturnPool);
        let handover = Some(recorder.handovers);
        let result = Ok(());
        let returned = FromCameras::PoolReturned { handover, result };
        assert_eq!(recorder.next(), returned);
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
            from_pulse: 8,
        }],
        ..Script::default()
    };
    let mut recorder = Recorder::start(script);
    let start = StartCapture {
        group_limit: Duration::from_millis(40),
        ..START
    };
    let pool = recorder.capture(&request(3), 6, start);
    counts::take_seven(&mut recorder, &pool);
    let (group, images) = recorder.group(&pool);
    assert_eq!(group.frames[&Camera1], Frame::Missing);
    assert_images(&images, &[(Camera2, 8), (Camera3, 8)].into());
    let fault = recorder.fault();
    assert_eq!(
        fault.error().to_string(),
        "camera1 delivered no image within 40 ms after the others"
    );
    let (groups, end) = stop(&mut recorder, &pool);
    assert_eq!(groups, 0);
    let received = |camera| end.boundaries.later.cameras[&camera].received;
    assert_eq!([Camera1, Camera2, Camera3].map(received), [7, 8, 8]);
    close(recorder);
}

/// All threads exist from the start on. Nothing can refuse one in the middle of a
/// recording, and images of several parts still arrive whole.
#[test]
fn a_capture_needs_no_new_threads() {
    let mut request = request(2);
    for camera in request.cameras.values_mut() {
        camera.settings.readout_region = ReadoutRegion::new(0, 0, 1100, 500).unwrap();
    }
    let mut recorder = Recorder::start(Script::default());
    let pool = recorder.default_capture(&request);
    assert!(pool.layout().shapes().all(|(_, shape)| shape.parts() > 1));
    recorder.group(&pool);
    // Counts all threads of the user, so this process gets no other one.
    let none = Rlimit {
        current: Some(1),
        maximum: Some(1),
    };
    let process = Pid::from_child(&recorder.process);
    prlimit(Some(process), Resource::Nproc, none).unwrap();
    for pulse in 2..=6 {
        let (_, images) = recorder.group(&pool);
        assert_images(&images, &[(Camera1, pulse), (Camera2, pulse)].into());
    }
    assert!(stop(&mut recorder, &pool).1.boundaries.settled());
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
    let started = |message: &_| matches!(message, FromCameras::Started(_, Ok(_)));
    assert!(messages.iter().all(started), "{messages:?}");
    drop(first);
    let (group, _) = recorder.group(&pool);
    assert_eq!(numbers(&group.frames), [2, 2]);
    assert_eq!(facts(&group.frames[&Camera1]).lost, 0);
}

#[test]
fn an_exhausted_pool_without_another_image_is_not_a_slot_wait() {
    let mut recorder = Recorder::start(Script {
        pace: Pace::RealTime,
        incidents: [Camera1, Camera2]
            .map(|camera| Incident::Silent {
                camera,
                from_pulse: 2,
            })
            .into(),
        ..Script::default()
    });
    let pool = recorder.capture(&request(2), 1, START);
    let (_, held) = recorder.group(&pool);
    // Keep the only grant until the missing image ends delivery. Read the
    // raw messages so that a spurious SlotWait cannot be skipped.
    let began = std::time::Instant::now();
    loop {
        assert!(began.elapsed() < support::PATIENCE);
        match recorder.receive().unwrap() {
            FromCameras::Started(_, Ok(_))
            | FromCameras::Counters(..)
            | FromCameras::Pulses(..) => {}
            FromCameras::Fault(_, fault) => {
                assert!(fault.error().to_string().contains("no camera delivered"));
                break;
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    drop(held);
    close(recorder);
}

#[test]
fn a_slot_wait_is_reported_once_for_each_capture_and_never_prevents_stop() {
    let mut recorder = Recorder::start(Script::default());
    let pool = recorder.capture(&request(2), 1, START);
    let (_, held) = recorder.group(&pool);
    for capture in 1..=2 {
        if capture == 2 {
            recorder.begin_capture(START);
        }
        let began = std::time::Instant::now();
        let mut reported = false;
        loop {
            assert!(began.elapsed() < support::PATIENCE);
            match recorder.receive().unwrap() {
                FromCameras::SlotWait(id) => {
                    assert_eq!(id, capture);
                    assert!(!reported);
                    reported = true;
                    recorder.send(ToCameras::Stop(cam_recorder_camera_protocol::StopCapture {
                        limit: Duration::from_millis(100),
                    }));
                }
                FromCameras::Stopped(id, Ok(end)) => {
                    assert_eq!(id, capture);
                    assert!(reported);
                    assert_eq!(end.triggers_stopped, Ok(()));
                    assert_eq!(end.acquisition_stopped, Ok(()));
                    break;
                }
                FromCameras::Started(_, Ok(_))
                | FromCameras::Counters(..)
                | FromCameras::Pulses(..)
                | FromCameras::LinkErrors(..) => {}
                other => panic!("unexpected {other:?}"),
            }
        }
    }
    drop(held);
    close(recorder);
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
fn a_survey_grounds_the_outputs_even_when_the_requested_image_is_too_large() {
    let bench = Bench::new();
    bench.leave_outputs_on();
    let mut recorder = Recorder::start(bench.script());
    let mut wrong = request(2);
    let camera = wrong.cameras.get_mut(&Camera2).unwrap();
    camera.settings.readout_region = ReadoutRegion::new(0, 0, 8192, 8192).unwrap();

    recorder.send(ToCameras::Survey(wrong.clone()));
    assert!(matches!(recorder.next(), FromCameras::Surveyed(Ok(_))));
    assert!(bench.board().is_safe());

    recorder.send(ToCameras::Open(wrong));
    let FromCameras::Opened(Err(error)) = recorder.next() else {
        panic!("the oversized image was accepted");
    };
    assert!(error.to_string().contains("larger than 32 MiB"));
    close(recorder);
    let board = bench.board();
    assert!(board.is_safe());
    assert_eq!(board.calls(Step::Discover), 1);
    assert_eq!(board.calls(Step::Open), 0);
    assert_eq!(board.calls(Step::Close), 1);
}

/// The driver would fail on its memory in a way that leaves the outputs unknown.
#[test]
fn a_region_that_no_camera_has_is_refused_before_the_board_is_used() {
    for (width, height) in [(1 << 62, 1), (1 << 40, 1 << 40), (8192, 2049)] {
        let bench = Bench::new();
        let mut recorder = Recorder::start(bench.script());
        let mut wrong = request(2);
        let camera = wrong.cameras.get_mut(&Camera2).unwrap();
        camera.settings.readout_region = ReadoutRegion::new(0, 0, width, height).unwrap();
        recorder.send(ToCameras::Open(wrong));
        let FromCameras::Opened(Err(error)) = recorder.next() else {
            panic!("opened");
        };
        let expected =
            format!("an image of camera2 with {width} x {height} pixels is larger than 32 MiB");
        assert_eq!(error.to_string(), expected);
        assert!(bench.board().log.is_empty());
        // Nothing was used, so the right request still works.
        recorder.open(&request(2));
        close(recorder);
    }
}

#[test]
fn a_frame_rate_that_is_none_is_refused_before_the_board_is_used() {
    let bench = Bench::new();
    let mut recorder = Recorder::start(bench.script());
    for rate in [f64::INFINITY, f64::NAN, 0.0, -200.0] {
        let mut wrong = request(1);
        wrong.hardware.frame_rate_hz = rate;
        recorder.send(ToCameras::Open(wrong));
        let FromCameras::Opened(Err(error)) = recorder.next() else {
            panic!("opened with {rate}");
        };
        let expected = format!("a frame rate of {rate} Hz is not possible");
        assert_eq!(error.to_string(), expected);
    }
    assert!(bench.board().log.is_empty());
    recorder.open(&request(1));
    close(recorder);
}

/// One of the two would get the images of the other with the wrong size.
#[test]
fn two_names_for_one_camera_are_refused_before_the_board_is_used() {
    let bench = Bench::new();
    let mut recorder = Recorder::start(bench.script());
    let mut wrong = request(3);
    let first = wrong.cameras[&Camera1].hardware_id.clone();
    wrong.cameras.get_mut(&Camera3).unwrap().hardware_id = first;
    recorder.send(ToCameras::Open(wrong));
    let FromCameras::Opened(Err(error)) = recorder.next() else {
        panic!("opened");
    };
    let expected = "camera1 and camera3 are the same camera synthetic-1";
    assert_eq!(error.to_string(), expected);
    assert!(bench.board().log.is_empty());
    recorder.open(&request(3));
    close(recorder);
}

/// The reader can accept image memory while the main thread is still
/// opening the cameras. The request before it must keep its place.
fn hand_over_during_open(
    bench: &Bench,
    earlier: impl FnOnce(&mut Recorder),
) -> (Recorder, ImagePool) {
    let request = request(1);
    let region = request.cameras[&Camera1].settings.readout_region;
    let shape = ImageShape::new(region, request.pixel_format).unwrap();
    let pool = pool(SlotLayout::new(&[(Camera1, shape)].into()).unwrap(), 6);
    let slow = Fault::Slow(Duration::from_millis(500));
    let mut recorder = Recorder::start(Script {
        faults: vec![PlannedFault::new(Step::Open, slow)],
        ..bench.script()
    });
    recorder.send(ToCameras::Open(request));
    earlier(&mut recorder);
    // PoolTaken before Opened proves this exercised the delayed request.
    recorder.hand_over(&pool);
    assert!(matches!(recorder.next(), FromCameras::Opened(Ok(_))));
    (recorder, pool)
}

#[test]
fn a_start_during_open_cannot_use_a_later_pool() {
    let bench = Bench::new();
    let (mut recorder, pool) = hand_over_during_open(&bench, |r| r.begin_capture(START));
    assert_eq!(
        recorder.next(),
        FromCameras::Started(
            1,
            Err(CameraError::NotPossibleNow(
                "the recorder sent no image slots".into()
            ))
        )
    );
    let board = bench.board();
    assert!(!board.has_begun(Step::StartAcquisition));
    assert!(!board.has_begun(Step::StartTriggers));

    // The failed attempt consumed its number, not the new image memory.
    recorder.grant(&pool);
    recorder.begin_capture(START);
    let (_, images) = recorder.group(&pool);
    assert_images(&images, &[(Camera1, 1)].into());
    drop(images);
    assert!(stop(&mut recorder, &pool).1.boundaries.settled());
    close(recorder);
}

#[test]
fn a_return_during_open_cannot_take_a_later_pool() {
    let bench = Bench::new();
    let (mut recorder, _pool) = hand_over_during_open(&bench, |r| r.send(ToCameras::ReturnPool));
    assert_eq!(
        recorder.next(),
        FromCameras::PoolReturned {
            handover: None,
            result: Ok(())
        }
    );
    recorder.send(ToCameras::ReturnPool);
    assert_eq!(
        recorder.next(),
        FromCameras::PoolReturned {
            handover: Some(1),
            result: Ok(())
        }
    );
    close(recorder);
}

#[test]
fn requests_at_the_wrong_time_are_refused_and_change_nothing() {
    let mut recorder = Recorder::start(Script::default());
    let refused = |message| match message {
        FromCameras::Opened(Err(OpenRefusal {
            error: CameraError::NotPossibleNow(text),
            readback: None,
        }))
        | FromCameras::Started(_, Err(CameraError::NotPossibleNow(text)))
        | FromCameras::Stopped(_, Err(CameraError::NotPossibleNow(text)))
        | FromCameras::PoolReturned {
            handover: Some(2),
            result: Err(CameraError::NotPossibleNow(text)),
        }
        | FromCameras::AcknowledgementRaised(Err(SwitchError {
            error: CameraError::NotPossibleNow(text),
            timing: None,
        })) => text,
        other => panic!("unexpected {other:?}"),
    };
    let pulse = |length| ToCameras::PulseAcknowledgement {
        length: Duration::from_secs(length),
    };
    let request = request(2);
    for (message, expected) in [
        (ToCameras::Start(1, START), "no camera is open"),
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
        (
            ToCameras::Start(2, START),
            "the recorder sent no image slots",
        ),
        (ToCameras::Stop(STOP), "no capture is running"),
    ] {
        recorder.send(message);
        assert_eq!(refused(recorder.next()), expected);
    }

    let other = support::request(3);
    let other = other.slot_layout(&Recorder::start(Script::default()).open(&other).applied);
    recorder.hand_over(&pool(other.unwrap(), 2));
    recorder.send(ToCameras::Start(3, START));
    let FromCameras::Started(_, Err(error)) = recorder.next() else {
        panic!("started with slots for other cameras");
    };
    assert_eq!(
        error.to_string(),
        "the image slots do not fit the applied settings"
    );
    // The second time there is none.
    for handover in [Some(1), None] {
        recorder.send(ToCameras::ReturnPool);
        let result = Ok(());
        let returned = FromCameras::PoolReturned { handover, result };
        assert_eq!(recorder.next(), returned);
    }

    let pool = pool(request.slot_layout(&opened.applied).unwrap(), 4);
    recorder.hand_over(&pool);
    recorder.send(ToCameras::Start(4, START));
    assert!(matches!(recorder.next(), FromCameras::Started(_, Ok(_))));
    recorder.send(ToCameras::ReturnPool);
    assert_eq!(refused(recorder.next()), "a capture is running");
    recorder.send(ToCameras::Start(5, START));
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
    let FromCameras::AcknowledgementRaised(Err(failure)) = recorder.next() else {
        panic!("no failure");
    };
    assert_eq!(
        failure.error,
        CameraError::Failed("the output stays".to_owned())
    );
    let high = failure.timing.unwrap();
    let FromCameras::AcknowledgementLowered(Ok(low)) = recorder.next() else {
        panic!("not lowered");
    };
    assert!(high.started <= high.completed && high.completed <= low.started);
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
            FromCameras::Group(_, group) => {
                groups += 1;
                drop(accept(&pool, group));
                recorder.grant(&pool);
            }
            FromCameras::AcknowledgementRaised(Ok(_)) => break,
            FromCameras::Started(_, Ok(_)) => {}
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
        if let FromCameras::Input(_, next) = recorder.next() {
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
    let expected = FromCameras::InputFailed(1, CameraError::Failed("no level".to_owned()));
    while recorder.next() != expected {}
}

#[test]
fn another_version_ends_the_process_before_a_camera_is_opened() {
    let bench = Bench::new();
    for role in Role::ALL {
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
fn even_a_refused_start_uses_up_its_number() {
    let mut recorder = Recorder::start(Script::default());
    recorder.send(ToCameras::Start(1, START));
    assert!(matches!(
        recorder.next(),
        FromCameras::Started(1, Err(CameraError::NotPossibleNow(_)))
    ));
    recorder.send(ToCameras::Start(1, START));
    assert_eq!(recorder.reason(), Some(ExitReason::WrongMessage));
}

/// Such requests would fill the memory while a call to the cameras hangs.
#[test]
fn a_request_that_comes_again_before_its_answer_is_wrong() {
    let bench = Bench::new();
    let mut recorder = Recorder::start(Script {
        faults: vec![PlannedFault::new(Step::Open, Fault::Hang)],
        ..bench.script()
    });
    recorder.send(ToCameras::Open(request(2)));
    bench.wait_for_board("the opening", |board| board.has_begun(Step::Open));
    recorder.send(ToCameras::Open(request(2)));
    assert_eq!(recorder.until_end(), []);
    // The board was being opened.
    assert_eq!(recorder.reason(), Some(ExitReason::OutputsUnknown));
}

#[test]
fn lost_images_are_counted_when_nobody_takes_them() {
    let mut recorder = Recorder::start(Script {
        pace: Pace::RealTime,
        ..Script::default()
    });
    let pool = recorder.capture(&request(2), 1, START);
    let (_, held) = recorder.group(&pool);
    // The driver keeps the images of 150 ms.
    std::thread::sleep(Duration::from_millis(220));
    drop(held);
    let lost = loop {
        let (group, _) = recorder.group(&pool);
        let facts = facts(&group.frames[&Camera2]);
        if facts.missing_before > 0 {
            break facts;
        }
    };
    assert!(lost.lost >= lost.missing_before);
    assert!(lost.number > 30);
}

/// The wait for a camera begins when the image of the one before is there.
#[test]
fn an_image_tells_how_long_the_process_waited_for_it() {
    let late = Duration::from_millis(8);
    let mut recorder = Recorder::start(Script {
        pace: Pace::RealTime,
        incidents: vec![Incident::LateImage {
            camera: Camera2,
            pulse: 12,
            by: late,
        }],
        ..Script::default()
    });
    let pool = recorder.default_capture(&request(2));
    let mut before = recorder.group(&pool).0;
    let mut longest = Duration::ZERO;
    for _ in 0..15 {
        let (group, _) = recorder.group(&pool);
        let images = [Camera1, Camera2].map(|camera| facts(&group.frames[&camera]));
        for (image, camera) in images.iter().zip([Camera1, Camera2]) {
            let last = facts(&before.frames[&camera]).received.0;
            assert!(image.waited <= Duration::from_nanos(image.received.0 - last));
        }
        let between = images[1].received.0 - images[0].received.0;
        assert!(images[1].waited <= Duration::from_nanos(between));
        longest = longest.max(images[1].waited);
        before = group;
    }
    assert!(longest >= late / 2, "{longest:?}");
}

/// The driver has several groups when the request comes, and a slot is free only later. An
/// answer between two of them would leave images from before the request for after it.
#[test]
fn the_boundary_is_found_after_every_group_that_the_driver_had() {
    let mut recorder = Recorder::start(Script {
        pace: Pace::RealTime,
        ..Script::default()
    });
    let pool = recorder.capture(&request(2), 1, START);
    let (_, held) = recorder.group(&pool);
    std::thread::sleep(Duration::from_millis(60));
    // Only the newest request is answered.
    recorder.send(ToCameras::FindBoundary {
        capture: 1,
        request: 6,
    });
    recorder.send(ToCameras::FindBoundary {
        capture: 1,
        request: 7,
    });
    let asked = MonotonicNanos::now().0;
    drop(held);
    recorder.grant(&pool);
    let (mut before, mut after) = (Vec::new(), Vec::new());
    let mut is_found = false;
    let mut resumed = None;
    while after.len() < 3 {
        match recorder.next() {
            FromCameras::Group(_, group) => {
                let (group, images) = accept(&pool, group);
                let arrivals = group
                    .frames
                    .values()
                    .map(|frame| facts(frame).transferred_ns);
                let groups = if is_found { &mut after } else { &mut before };
                groups.push(arrivals.max().unwrap());
                // Hold the only slot again, after the first batch was counted.
                if before.len() == 3 && !is_found {
                    std::thread::sleep(Duration::from_millis(30));
                    resumed = Some(MonotonicNanos::now().0);
                }
                drop(images);
                recorder.grant(&pool);
            }
            FromCameras::BoundaryFound {
                capture: 1,
                request,
            } => {
                assert_eq!((request, is_found), (7, false));
                is_found = true;
            }
            FromCameras::Started(_, Ok(_)) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    let is_old = |at: &&u64| **at <= asked;
    assert!(before.iter().filter(is_old).count() >= 3, "{before:?}");
    let resumed = resumed.unwrap();
    assert!(
        !after.iter().any(|at| *at <= resumed),
        "{resumed} {after:?}"
    );
}

/// Messages of a recorder in any order, with a part of them destroyed.
fn conversation() -> impl Strategy<Value = Vec<u8>> {
    let valid = (0..10_u8).prop_map(|kind| {
        let message = match kind {
            0 => ToCameras::Open(request(2)),
            1 => ToCameras::Start(1, START),
            2 => ToCameras::Stop(STOP),
            3 => ToCameras::ReturnPool,
            4 => ToCameras::PulseAcknowledgement { length: QUIET },
            5 => ToCameras::LowerAcknowledgement,
            6 => ToCameras::TakePool { handover: 1 },
            7 => ToCameras::Alive { read: 0 },
            8 => ToCameras::FindBoundary {
                capture: 1,
                request: 1,
            },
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
