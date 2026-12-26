//! The numbers that prove at the end what happened to every pulse.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{
    CameraError, CaptureEnd, CaptureFault, CounterReading, Frame, FromCameras, ImageStatus,
    MonotonicNanos, StartCapture, StopCapture, ToCameras,
};
use cam_recorder_camera_simulation::{
    FIRST_PULSE_COUNT, Fault, Incident, Pace, PlannedFault, Script, Step, TRANSFER_ERROR,
};
use cam_recorder_images::ImagePool;
use cam_recorder_model::CameraName::{Camera1, Camera2, Camera3};

use crate::{
    close, facts, numbers,
    recorder::{Recorder, accept},
    stop,
    support::{Bench, START, STOP, pool, request},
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
            .map(|camera| camera.frames_lost.clone())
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
    let start = StartCapture {
        // Longer than two periods, so nobody takes the pause for silence.
        group_limit: Duration::from_secs(2),
        quiet: Duration::from_millis(400),
        ..START
    };
    let _pool = recorder.capture(&request, 6, start);
    loop {
        match recorder.next() {
            FromCameras::Group(_) | FromCameras::Started(Ok(_)) => {}
            FromCameras::Fault(fault) => {
                let error = fault.error().to_string();
                assert!(error.contains("every second pulse"), "{error}");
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
/// Too short for a call to the cameras that takes [`LONG_CALL`].
const SHORT_STOP: StopCapture = StopCapture {
    limit: Duration::from_millis(30),
};
const LONG_CALL: Duration = Duration::from_millis(300);

/// Stops while the call `step` runs, and returns the images of each camera that were
/// delivered, and the end.
fn stop_during(step: Step, call: Duration, incidents: Vec<Incident>) -> ([u64; 2], CaptureEnd) {
    let bench = Bench::new();
    let mut recorder = Recorder::start(Script {
        faults: vec![PlannedFault::new(step, Fault::Slow(call))],
        incidents,
        ..bench.script()
    });
    let pool = recorder.capture(&request(2), 4, START);
    bench.wait_for_board("the call", |board| board.has_begun(step));
    recorder.send(ToCameras::Stop(SHORT_STOP));
    let mut delivered = [0; 2];
    loop {
        match recorder.next() {
            FromCameras::Group(group) => {
                let frames = accept(&pool, group).0.frames;
                for (count, camera) in delivered.iter_mut().zip([Camera1, Camera2]) {
                    let frame = frames.get(&camera);
                    *count += u64::from(matches!(frame, Some(Frame::Delivered(_))));
                }
            }
            FromCameras::Stopped(end) => return (delivered, end.unwrap()),
            _ => {}
        }
    }
}

/// No group may follow the last counts, whatever the capture does at that moment.
#[test]
fn the_last_counts_contain_every_group() {
    for step in [
        Step::ReleaseImage {
            camera: Camera1,
            pulse: 1,
        },
        Step::TakeImage {
            camera: Camera2,
            pulse: 1,
        },
    ] {
        let (delivered, end) = stop_during(step, LONG_CALL, Vec::new());
        let later = &end.boundaries.later;
        let counted = [Camera1, Camera2].map(|camera| later.cameras[&camera].received);
        assert_eq!(delivered, counted, "{step:?}");
        assert!(end.boundaries.is_complete, "{step:?}");
        assert_eq!(end.acquisition_stopped, Ok(()));
    }
}

/// The only image is in the hand of the capture while the counts are read.
#[test]
fn a_stop_does_not_overlook_an_image_that_is_being_taken() {
    let step = Step::TakeImage {
        camera: Camera1,
        pulse: 1,
    };
    let silent = Incident::Silent {
        camera: Camera2,
        from_pulse: 1,
    };
    let (_, end) = stop_during(step, LONG_CALL, vec![silent.clone()]);
    assert!(!end.boundaries.settled(), "{end:?}");

    // This call does not return before the capture is given up.
    let (delivered, end) = stop_during(step, Duration::from_secs(3), vec![silent]);
    assert_eq!(delivered, [0, 0]);
    assert!(!end.boundaries.is_complete && !end.boundaries.settled());
    assert!(end.acquisition_stopped.is_err());
}

/// The image of the call that was too late is not lost from the counts.
#[test]
fn a_capture_that_was_given_up_can_be_stopped_later() {
    let bench = Bench::new();
    let step = Step::TakeImage {
        camera: Camera1,
        pulse: 1,
    };
    let long = Fault::Slow(Duration::from_millis(1500));
    let mut recorder = Recorder::start(Script {
        faults: vec![PlannedFault::new(step, long)],
        ..bench.script()
    });
    let pool = recorder.capture(&request(2), 4, START);
    bench.wait_for_board("the call", |board| board.has_begun(step));
    recorder.send(ToCameras::Stop(SHORT_STOP));
    let next_end = |recorder: &mut Recorder| loop {
        match recorder.next() {
            FromCameras::Stopped(end) => return end.unwrap(),
            FromCameras::Started(Ok(_)) => {}
            other => panic!("unexpected {other:?}"),
        }
    };
    assert!(next_end(&mut recorder).acquisition_stopped.is_err());
    std::thread::sleep(Duration::from_secs(1));
    recorder.send(ToCameras::Stop(SHORT_STOP));
    let end = next_end(&mut recorder);
    assert_eq!(end.acquisition_stopped, Ok(()));
    let camera = &end.boundaries.later.cameras[&Camera1];
    assert_eq!((camera.received, camera.queued.clone()), (0, Ok(1)));
    drop(pool);
    close(recorder);
}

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

/// Nothing else says that the camera missed a pulse, and the last one is as important
/// as the others.
#[test]
fn a_missing_acknowledgement_is_in_the_reports_of_its_capture() {
    let pulse = 4;
    let mut recorder = Recorder::start(Script {
        incidents: vec![Incident::SkippedPulse {
            camera: Camera2,
            pulse,
        }],
        ..Script::default()
    });
    let pool = recorder.default_capture(&request(2));
    let mut reports = Vec::new();
    let mut groups = 0;
    loop {
        match recorder.receive().unwrap() {
            FromCameras::Counters(report) => {
                let missing = |camera| report.cameras[&camera].trigger_acks_missing.clone();
                reports.push([Camera1, Camera2].map(missing));
            }
            FromCameras::Group(group) => {
                drop(accept(&pool, group));
                recorder.grant(&pool);
                groups += 1;
                if groups == pulse {
                    recorder.send(ToCameras::Stop(STOP));
                }
            }
            FromCameras::Stopped(_) => break,
            _ => {}
        }
    }
    let counts = |numbers: [u64; 2]| Some(numbers.map(CounterReading::Value));
    assert_eq!(reports.first().cloned(), counts([0, 0]));
    assert_eq!(reports.last().cloned(), counts([0, 1]));
}

/// The process itself reports this, so its counts say what happened. Nobody has to
/// kill it.
#[test]
fn silence_of_all_cameras_is_a_fault_with_all_counts() {
    let silent = [Camera1, Camera2].map(|camera| Incident::Silent {
        camera,
        from_pulse: 4,
    });
    let bench = Bench::new();
    let mut recorder = Recorder::start(Script {
        incidents: silent.into(),
        pace: Pace::RealTime,
        ..bench.script()
    });
    let start = StartCapture {
        group_limit: Duration::from_millis(100),
        ..START
    };
    let pool = recorder.capture(&request(2), 6, start);
    for number in 1..=3 {
        assert_eq!(numbers(&recorder.group(&pool).0.frames), [number; 2]);
    }
    let begin = Instant::now();
    let fault = recorder.fault();
    assert!(begin.elapsed() < Duration::from_secs(1));
    assert_eq!(
        fault,
        CameraError::Failed("no camera delivered an image within 100 ms".to_owned()).into()
    );
    // Nobody takes images any more, so the pulses stop without a request.
    bench.wait_for_board("the end of the pulses", |board| !board.pulses_running);
    let (groups, end) = stop(&mut recorder, &pool);
    assert_eq!(groups, 0);
    assert!(end.boundaries.settled() && pulses(&end) > 3);
    for camera in [Camera1, Camera2] {
        assert_eq!(end.boundaries.later.cameras[&camera].received, 3);
        assert_eq!(end.lost[&camera], Ok(0));
    }
    close(recorder);
}

/// Without pulses there is nothing to wait for.
#[test]
fn silence_after_the_pulses_is_no_fault() {
    let mut recorder = Recorder::start(Script::default());
    let start = StartCapture {
        group_limit: Duration::from_millis(40),
        quiet: Duration::from_millis(200),
        ..START
    };
    let pool = recorder.capture(&request(2), 6, start);
    recorder.group(&pool);
    // Fails with any message but groups and the end.
    let (_, end) = stop(&mut recorder, &pool);
    assert!(end.boundaries.settled());
    close(recorder);
}

/// Closing stops the pulses as well.
#[test]
fn silence_after_closing_is_no_fault() {
    let slow = PlannedFault::new(Step::StopTriggers, Fault::Slow(Duration::from_millis(700)));
    let mut recorder = Recorder::start(Script {
        pace: Pace::RealTime,
        faults: vec![slow.after_effect()],
        ..Script::default()
    });
    let start = StartCapture {
        group_limit: Duration::from_millis(300),
        ..START
    };
    let pool = recorder.capture(&request(2), 100, start);
    recorder.group(&pool);
    recorder.send(ToCameras::Close);
    let messages = recorder.until_end();
    let is_fault = |message: &FromCameras| matches!(message, FromCameras::Fault(_));
    assert!(!messages.iter().any(is_fault), "{messages:?}");
    assert!(matches!(
        messages.last(),
        Some(FromCameras::Closed(Some(_)))
    ));
}

#[test]
fn a_report_says_why_it_has_no_counters() {
    let text = "the board is busy";
    let mut recorder = Recorder::start(Script {
        faults: vec![PlannedFault::new(
            Step::ReadCounters,
            Fault::Fail(text.to_owned()),
        )],
        ..Script::default()
    });
    let _pool = recorder.default_capture(&request(1));
    let report = loop {
        if let FromCameras::Counters(report) = recorder.receive().unwrap() {
            break report;
        }
    };
    let expected = CounterReading::unavailable(text, None);
    assert_eq!(report.cameras[&Camera1].trigger_acks_missing, expected);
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
    let start = StartCapture { quiet, ..START };
    let _pool = recorder.capture(&request(2), 4, start);
    while !matches!(recorder.next(), FromCameras::Started(Ok(_))) {}
    assert!(begin.elapsed() >= quiet);
    let begin = Instant::now();
    recorder.send(ToCameras::Stop(STOP));
    while !matches!(recorder.next(), FromCameras::Stopped(Ok(_))) {}
    assert!(begin.elapsed() >= quiet);
}

/// Until then the start can have an error instead. There is no slot for the eighth
/// group before it was answered.
pub fn take_seven(recorder: &mut Recorder, pool: &ImagePool) {
    let mut before = 0;
    loop {
        match recorder.next() {
            FromCameras::Group(group) => drop(accept(pool, group)),
            FromCameras::Started(Ok(_)) => break,
            other => panic!("unexpected {other:?}"),
        }
        before += 1;
    }
    for _ in before..7 {
        recorder.group(pool);
    }
}

/// What an event about it needs: camera, status, number, code and text.
#[test]
fn an_image_that_cannot_be_used_ends_the_groups_with_its_facts() {
    let (camera, pulse) = (Camera2, 8);
    let incident = |incident| Script {
        incidents: vec![incident],
        ..Script::default()
    };
    for (script, status, error_code, text) in [
        (
            incident(Incident::CorruptImage { camera, pulse }),
            ImageStatus::Corrupt,
            Some(TRANSFER_ERROR),
            "the transfer damaged the image",
        ),
        (
            incident(Incident::ShortImage { camera, pulse }),
            ImageStatus::Incomplete,
            None,
            "camera2 delivered an image of",
        ),
    ] {
        let mut recorder = Recorder::start(script);
        let pool = recorder.default_capture(&request(2));
        take_seven(&mut recorder, &pool);
        let (group, images) = recorder.group(&pool);
        assert!(matches!(group.frames[&Camera1], Frame::Delivered(_)));
        assert!(images.image(camera).is_none());
        let Frame::Failed(image) = &group.frames[&camera] else {
            panic!("{:?}", group.frames);
        };
        assert_eq!(
            (image.number, image.status, image.error_code),
            (Some(8), status, error_code)
        );
        assert!(image.error.to_string().contains(text), "{}", image.error);
        let image = image.clone();
        let fault = CaptureFault::Image {
            camera,
            image,
            others: BTreeMap::new(),
        };
        assert_eq!(recorder.fault(), fault);
        let (groups, end) = stop(&mut recorder, &pool);
        assert_eq!(groups, 0);
        assert_eq!(end.boundaries.later.cameras[&camera].received, 7);
    }
}

/// A failed image is in no count, so each one has to be in a message.
#[test]
fn a_fault_names_every_image_of_the_group_that_failed() {
    let corrupt = [Camera1, Camera2].map(|camera| Incident::CorruptImage { camera, pulse: 8 });
    let mut recorder = Recorder::start(Script {
        incidents: corrupt.into(),
        ..Script::default()
    });
    let pool = recorder.default_capture(&request(2));
    take_seven(&mut recorder, &pool);
    recorder.grant(&pool);
    let CaptureFault::Image {
        camera,
        image,
        others,
    } = recorder.fault()
    else {
        panic!("no fault of an image");
    };
    assert_eq!((camera, image.number), (Camera1, Some(8)));
    let others: Vec<_> = others
        .iter()
        .map(|(name, image)| (*name, image.number))
        .collect();
    assert_eq!(others, [(Camera2, Some(8))]);
}

/// The recorder can hold every slot because it is stuck, which the missing camera may
/// have caused.
#[test]
fn a_missing_camera_is_reported_without_a_free_slot() {
    let limit = Duration::from_millis(40);
    let start = StartCapture {
        group_limit: limit,
        ..START
    };
    for wait in [Duration::ZERO, 12 * limit] {
        let silent = Incident::Silent {
            camera: Camera2,
            from_pulse: 15,
        };
        let mut recorder = Recorder::start(Script {
            incidents: vec![silent],
            ..Script::default()
        });
        let pool = recorder.capture(&request(2), 7, start);
        take_seven(&mut recorder, &pool);
        let _held: Vec<_> = (0..7).map(|_| recorder.group(&pool)).collect();
        std::thread::sleep(limit + wait);
        recorder.send(ToCameras::Stop(SHORT_STOP));
        let fault = recorder.fault();
        let missing = "camera2 delivered no image within 40 ms after the others";
        assert_eq!(fault.error().to_string(), missing);
        let FromCameras::Stopped(Ok(end)) = recorder.next() else {
            panic!("more than a fault");
        };
        // The image of the other camera was taken and never sent.
        let camera = &end.boundaries.later.cameras[&Camera1];
        assert_eq!(camera.received, 14);
        assert!(camera.queued.clone().unwrap() >= 1);
    }
}

/// The last image can still be exposed at both readings, and nothing would show it.
#[test]
fn a_quiet_time_in_which_an_image_can_be_on_its_way_is_refused() {
    let mut recorder = Recorder::start(Script::default());
    let mut request = request(2);
    let camera = request.cameras.get_mut(&Camera2).unwrap();
    camera.settings.exposure_time_us = 3_000.0;
    let opened = recorder.open(&request);
    let shortest = opened.shortest_quiet();
    // 5 ms are one period.
    assert!(shortest > Duration::from_millis(8) && shortest < Duration::from_millis(9));
    let pool = pool(request.slot_layout(&opened.applied).unwrap(), 6);
    recorder.hand_over(&pool);
    let start = |quiet| StartCapture { quiet, ..START };
    let too_short = shortest - Duration::from_micros(1);
    // Such a limit for a group would find a silence before the first image.
    let short_limit = StartCapture {
        group_limit: too_short + Duration::from_millis(5),
        ..START
    };
    for (start, name) in [
        (start(too_short), "a quiet time of "),
        (short_limit, "a limit for a group of "),
    ] {
        recorder.send(ToCameras::Start(start));
        let FromCameras::Started(Err(error)) = recorder.next() else {
            panic!("it was accepted");
        };
        let error = error.to_string();
        assert!(
            error.starts_with(name) && error.contains("is too short"),
            "{error}"
        );
    }
    recorder.send(ToCameras::Start(start(shortest)));
    recorder.group(&pool);
    assert!(stop(&mut recorder, &pool).1.boundaries.settled());
}

/// The first pulse only comes after a period, and then its images are on their way.
#[test]
fn the_shortest_limit_for_a_group_is_enough_for_the_first_image() {
    let late = [Camera1, Camera2].map(|camera| Incident::LateImage {
        camera,
        pulse: 1,
        by: Duration::from_millis(100),
    });
    let mut recorder = Recorder::start(Script {
        incidents: late.into(),
        pace: Pace::RealTime,
        ..Script::default()
    });
    let mut request = request(2);
    request.hardware.frame_rate_hz = 4.0;
    let opened = recorder.open(&request);
    let pool = pool(request.slot_layout(&opened.applied).unwrap(), 6);
    recorder.hand_over(&pool);
    recorder.send(ToCameras::Start(StartCapture {
        group_limit: opened.shortest_group_limit(),
        quiet: opened.shortest_quiet(),
        ..START
    }));
    let (group, _) = recorder.group(&pool);
    assert_eq!(numbers(&group.frames), [1, 1]);
}

/// The time without an image counts, and neither the time since the start nor the
/// time before the pulses.
#[test]
fn a_capture_may_take_longer_than_the_limit_for_a_group() {
    let limit = Duration::from_millis(400);
    let mut recorder = Recorder::start(Script {
        pace: Pace::RealTime,
        ..Script::default()
    });
    let mut request = request(2);
    request.hardware.frame_rate_hz = 20.0;
    let start = StartCapture {
        group_limit: limit,
        quiet: limit + Duration::from_millis(100),
        ..START
    };
    let pool = recorder.capture(&request, 6, start);
    recorder.group(&pool);
    let first = Instant::now();
    while first.elapsed() < 2 * limit {
        // Fails with any message but groups.
        recorder.group(&pool);
    }
    assert!(stop(&mut recorder, &pool).1.boundaries.settled());
}

#[test]
fn an_image_that_cannot_be_given_back_ends_the_groups() {
    let step = Step::ReleaseImage {
        camera: Camera2,
        pulse: 8,
    };
    let text = "not given back".to_owned();
    let mut recorder = Recorder::start(Script {
        faults: vec![PlannedFault::new(step, Fault::Fail(text.clone()))],
        ..Script::default()
    });
    let pool = recorder.default_capture(&request(2));
    take_seven(&mut recorder, &pool);
    let (_, images) = recorder.group(&pool);
    assert!(images.image(Camera2).is_some());
    drop(images);
    let fault = CaptureFault::Other(CameraError::Failed(text));
    assert_eq!(recorder.fault(), fault);
    let (groups, end) = stop(&mut recorder, &pool);
    assert_eq!(groups, 0);
    assert_eq!(end.boundaries.later.cameras[&Camera2].received, 8);
}
