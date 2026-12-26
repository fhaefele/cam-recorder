//! The numbers that prove at the end what happened to every pulse.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{
    CameraError, CaptureEnd, CounterReading, Frame, FromCameras, MonotonicNanos, StopCapture,
    ToCameras,
};
use cam_recorder_camera_simulation::{
    FIRST_PULSE_COUNT, Fault, Incident, Pace, PlannedFault, Script, Step,
};
use cam_recorder_model::CameraName::{Camera1, Camera2, Camera3};

use crate::{
    facts, numbers,
    recorder::Recorder,
    stop,
    support::{START, STOP, request},
};

/// The pulses between the start and the end of a capture. The counter starts at
/// [`FIRST_PULSE_COUNT`] and has 16 bits.
fn pulses(end: &CaptureEnd) -> u64 {
    let count = end.boundaries.later.pulse_count.clone().unwrap() as u16;
    count.wrapping_sub(FIRST_PULSE_COUNT as u16).into()
}

#[test]
fn lost_images_are_in_the_counts_at_the_end() {
    let lost = [(Camera1, [2, 3]), (Camera2, [4, 5]), (Camera3, [1, 6])];
    let lost = lost
        .into_iter()
        .flat_map(|(camera, pulses)| pulses.map(|pulse| Incident::LostImage { camera, pulse }));
    // After the last image, so only a late reading has it.
    let late = Incident::LostAfterStop { camera: Camera2 };
    let mut recorder = Recorder::start(Script {
        incidents: lost.chain([late]).collect(),
        ..Script::default()
    });
    let pool = recorder.default_capture(&request(3));
    for _ in 0..5 {
        recorder.group(&pool);
    }
    let (_, end) = stop(&mut recorder, &pool);
    let lost = BTreeMap::from([(Camera1, 2), (Camera2, 3), (Camera3, 2)]);
    let counted = lost.iter().map(|(&camera, &lost)| (camera, Ok(lost)));
    assert_eq!(end.lost, counted.collect());
    let received = end.boundaries.later.cameras[&Camera1].received;
    assert_eq!(received + 2, pulses(&end));

    // The counters of the board show them as well, and no start sets them back.
    recorder.send(ToCameras::Start(START));
    let report = loop {
        if let FromCameras::Counters(report) = recorder.receive().unwrap() {
            break report;
        }
    };
    let counters = &report.cameras;
    let on_board = lost.into_values().map(CounterReading::Value);
    assert!(
        counters
            .values()
            .map(|camera| camera.frames_lost)
            .eq(on_board)
    );
}

/// Real cameras do this silently if they make more images than the link carries.
#[test]
fn a_camera_that_answers_every_second_pulse_shows_only_in_the_counts() {
    let mut recorder = Recorder::start(Script {
        incidents: vec![Incident::HalfRate],
        ..Script::default()
    });
    let pool = recorder.default_capture(&request(2));
    for number in 1..=20 {
        let (group, _) = recorder.group(&pool);
        assert_eq!(numbers(&group.frames), [number; 2]);
        for frame in group.frames.values() {
            let facts = facts(frame);
            assert_eq!((facts.missing_before, facts.lost), (0, 0));
        }
    }
    let (_, end) = stop(&mut recorder, &pool);
    assert!(end.boundaries.settled());
    assert!(end.lost.values().all(|lost| *lost == Ok(0)));
    for camera in end.boundaries.later.cameras.values() {
        assert_eq!(camera.received, pulses(&end).div_ceil(2));
    }
}

#[test]
fn images_without_a_slot_are_counted_as_queued() {
    // At this pace no pulse comes while an image in hand waits for its slot. In
    // real time they also fill the driver.
    for (pace, in_driver) in [(Pace::WhenTaken, false), (Pace::RealTime, true)] {
        let mut recorder = Recorder::start(Script {
            pace,
            ..Script::default()
        });
        let pool = recorder.capture(&request(2), 1, START);
        let (_, held) = recorder.group(&pool);
        std::thread::sleep(Duration::from_millis(60));
        recorder.send(ToCameras::Stop(StopCapture {
            limit: Duration::from_millis(100),
            ..STOP
        }));
        let end = loop {
            match recorder.next() {
                FromCameras::Stopped(end) => break end.unwrap(),
                FromCameras::Started(Ok(_)) => {}
                other => panic!("unexpected {other:?}"),
            }
        };
        assert!(!end.boundaries.settled());
        for (camera, count) in &end.boundaries.later.cameras {
            assert_eq!(count.received, 1);
            let queued = count.queued.clone().unwrap();
            assert_eq!(queued > 1, in_driver, "{count:?}");
            let known = count.received + queued + end.lost[camera].clone().unwrap();
            assert_eq!(known, pulses(&end));
        }
        drop(held);
    }
}

/// The counts prove that the recording is complete, whatever fails after it.
#[test]
fn a_step_of_a_stop_that_fails_leaves_the_results_of_the_others() {
    let fault = |step, text: &str| PlannedFault::new(step, Fault::Fail(text.to_owned()));
    let mut recorder = Recorder::start(Script {
        faults: vec![
            fault(Step::StopAcquisition, "still acquiring"),
            fault(Step::ReadLostImages { camera: Camera1 }, "no answer"),
        ],
        ..Script::default()
    });
    let pool = recorder.default_capture(&request(2));
    recorder.group(&pool);
    let (_, end) = stop(&mut recorder, &pool);
    let failed = |text: &str| CameraError::Failed(text.to_owned());
    assert_eq!(end.triggers_stopped, Ok(()));
    assert_eq!(end.acquisition_stopped, Err(failed("still acquiring")));
    let lost = [(Camera1, Err(failed("no answer"))), (Camera2, Ok(0))];
    assert_eq!(end.lost, lost.into());
    assert!(end.boundaries.settled());
    for camera in end.boundaries.later.cameras.values() {
        assert_eq!(camera.received, pulses(&end));
    }
}

/// Without an answer of the generator nobody knows whether it is quiet.
#[test]
fn a_start_without_a_pulse_count_says_why() {
    let error = "the counter does not answer".to_owned();
    let mut recorder = Recorder::start(Script {
        faults: vec![
            PlannedFault::new(Step::ReadPulseCount, Fault::Fail(error.clone())).times(u32::MAX),
        ],
        ..Script::default()
    });
    let _pool = recorder.default_capture(&request(1));
    let answer = FromCameras::Started(Err(CameraError::Failed(error)));
    assert_eq!(recorder.next(), answer);
}

#[test]
fn every_image_has_the_time_of_its_receipt() {
    let before = MonotonicNanos::now();
    let mut recorder = Recorder::start(Script {
        pace: Pace::RealTime,
        ..Script::default()
    });
    let pool = recorder.default_capture(&request(3));
    let mut last = before;
    for _ in 0..5 {
        let group = loop {
            match recorder.next() {
                FromCameras::Group(group) => break group,
                FromCameras::Started(Ok(_)) => {}
                other => panic!("unexpected {other:?}"),
            }
        };
        for frame in group.frames.values() {
            let facts = facts(frame);
            assert!(facts.received.0 >= facts.transferred_ns);
            assert!(last <= facts.received && facts.received <= group.finished);
            last = facts.received;
        }
        last = group.finished;
        drop(pool.accept(group.slot).unwrap());
        recorder.grant(&pool);
    }
}

#[test]
fn the_readings_at_a_start_and_a_stop_are_the_quiet_time_apart() {
    let quiet = Duration::from_millis(120);
    let mut recorder = Recorder::start(Script::default());
    let begin = Instant::now();
    let start = cam_recorder_camera_protocol::StartCapture { quiet, ..START };
    let _pool = recorder.capture(&request(2), 4, start);
    while !matches!(recorder.next(), FromCameras::Started(Ok(_))) {}
    assert!(begin.elapsed() >= quiet);
    let begin = Instant::now();
    recorder.send(ToCameras::Stop(StopCapture { quiet, ..STOP }));
    while !matches!(recorder.next(), FromCameras::Stopped(Ok(_))) {}
    assert!(begin.elapsed() >= quiet);
}

#[test]
fn an_image_that_cannot_be_copied_or_given_back_ends_the_groups() {
    let (camera, pulse) = (Camera2, 3);
    let short = Script {
        incidents: vec![Incident::ShortImage { camera, pulse }],
        ..Script::default()
    };
    let held = Script {
        faults: vec![PlannedFault::new(
            Step::ReleaseImage { camera, pulse },
            Fault::Fail("not given back".to_owned()),
        )],
        ..Script::default()
    };
    for (script, is_usable) in [(short, false), (held, true)] {
        let mut recorder = Recorder::start(script);
        let pool = recorder.default_capture(&request(2));
        for _ in 0..2 {
            recorder.group(&pool);
        }
        let (group, images) = recorder.group(&pool);
        assert!(matches!(group.frames[&Camera1], Frame::Delivered(_)));
        let failure = match &group.frames[&camera] {
            Frame::Delivered(_) => None,
            Frame::Failed(error) => Some(error.clone()),
            Frame::Missing => panic!("it was delivered"),
        };
        assert_eq!(failure.is_none(), is_usable);
        assert_eq!(images.image(camera).is_some(), is_usable);
        let FromCameras::Fault(fault) = recorder.next() else {
            panic!("no fault");
        };
        assert_eq!(
            fault,
            failure.unwrap_or_else(|| { CameraError::Failed("not given back".to_owned()) })
        );
        let (groups, end) = stop(&mut recorder, &pool);
        assert_eq!(groups, 0);
        let received = end.boundaries.later.cameras[&camera].received;
        assert_eq!(received, if is_usable { 3 } else { 2 });
    }
}
