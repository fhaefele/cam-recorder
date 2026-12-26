//! The numbers that prove at the end what happened to every pulse.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{
    CaptureEnd, CounterReading, Frame, FromCameras, MonotonicNanos, StopCapture, ToCameras,
};
use cam_recorder_camera_simulation::{
    FIRST_PULSE_COUNT, Fault, Incident, Pace, PlannedFault, Script, Step,
};
use cam_recorder_model::CameraName::{Camera1, Camera2, Camera3};

use crate::{
    facts,
    recorder::{Recorder, accept},
    stop,
    support::{Bench, START, STOP, request},
};

/// The pulses between the start and the end of a capture. The counter starts at
/// [`FIRST_PULSE_COUNT`] and has 16 bits.
fn pulses(end: &CaptureEnd) -> u64 {
    let count = end.boundaries.later.pulse_count as u16;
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
    assert_eq!(end.lost, lost);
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

/// They allow a comparison of the clocks of board and host.
#[test]
fn the_pulses_are_read_regularly_with_the_time_before_each_reading() {
    let begin = MonotonicNanos::now();
    let mut recorder = Recorder::start(Script {
        pace: Pace::RealTime,
        ..Script::default()
    });
    let _pool = recorder.default_capture(&request(2));
    let mut readings = Vec::new();
    while readings.len() < 14 {
        if let FromCameras::Pulses(reading) = recorder.receive().unwrap() {
            let count = reading.count.unwrap() as u16;
            let pulses = count.wrapping_sub(FIRST_PULSE_COUNT as u16);
            readings.push((reading.before, f64::from(pulses)));
        }
    }
    let regular = 13 * START.pulse_reading_interval;
    assert!(readings[13].0.since(begin) >= regular);

    // Each count belongs to a moment between its own time and the next one.
    readings.retain(|&(_, pulses)| pulses > 0.0);
    let expected = |from: usize, to: usize| {
        let (from, to) = (readings[from].0, readings[to].0);
        200.0 * to.since(from).as_secs_f64()
    };
    let last = readings.len() - 2;
    let pulses = readings[last].1 - readings[0].1;
    assert!(pulses >= expected(1, last) - 1.0, "{readings:?}");
    assert!(pulses <= expected(0, last + 1) + 1.0, "{readings:?}");
}

/// Real cameras do this silently if they make more images than the link carries.
#[test]
fn cameras_that_answer_every_second_pulse_are_an_error_of_the_start() {
    for pace in [Pace::WhenTaken, Pace::RealTime] {
        let bench = Bench::new();
        let mut recorder = Recorder::start(Script {
            pace,
            incidents: vec![Incident::HalfRate],
            ..bench.script()
        });
        recorder.default_capture(&request(2));
        let error = loop {
            match recorder.next() {
                FromCameras::Group(_) => {}
                FromCameras::Started(Err(error)) => break error,
                other => panic!("unexpected {other:?}"),
            }
        };
        let text = error.to_string();
        assert!(
            text.starts_with("camera1 answers only every second pulse"),
            "{text}"
        );
        assert!(!bench.board().pulses_running);
    }
}

/// Not even a slow capture goes on with such cameras.
#[test]
fn cameras_that_answer_every_second_slow_pulse_are_a_fault() {
    let mut recorder = Recorder::start(Script {
        pace: Pace::RealTime,
        incidents: vec![Incident::HalfRate],
        ..Script::default()
    });
    let mut request = request(2);
    request.hardware.frame_rate_hz = 3.0;
    recorder.default_capture(&request);
    loop {
        match recorder.next() {
            FromCameras::Group(_) | FromCameras::Started(Ok(_)) => {}
            FromCameras::Fault(error) => {
                assert!(error.to_string().contains("every second pulse"), "{error}");
                return;
            }
            other => panic!("unexpected {other:?}"),
        }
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
            assert_eq!(count.queued > 1, in_driver, "{count:?}");
            let known = count.received + count.queued + end.lost[camera];
            assert_eq!(known, pulses(&end));
        }
        drop(held);
    }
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
    // There is no slot for it before the test takes images.
    let (camera, pulse) = (Camera2, 8);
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
        let mut before = 0;
        loop {
            match recorder.next() {
                FromCameras::Group(group) => drop(accept(&pool, group)),
                FromCameras::Started(Ok(_)) => break,
                other => panic!("unexpected {other:?}"),
            }
            before += 1;
        }
        for _ in before..7 {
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
            failure.unwrap_or_else(|| {
                cam_recorder_camera_protocol::CameraError::Failed("not given back".to_owned())
            })
        );
        let (groups, end) = stop(&mut recorder, &pool);
        assert_eq!(groups, 0);
        let received = end.boundaries.later.cameras[&camera].received;
        assert_eq!(received, if is_usable { 8 } else { 7 });
    }
}
