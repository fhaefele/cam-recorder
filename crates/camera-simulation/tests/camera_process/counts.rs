//! The numbers that prove at the end what happened to every pulse.

use std::{
    collections::BTreeMap,
    os::unix::process::ExitStatusExt,
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{
    CameraError, CaptureEnd, CaptureFault, CaptureStart, CounterReading, Frame, FromCameras,
    ImageStatus, LINK_ERRORS_LIMIT, LinkErrorRise, MonotonicNanos, PulseReading, QuietBoundaries,
    StartCapture, StopCapture, ToCameras,
};
use cam_recorder_camera_simulation::{
    FIRST_PULSE_COUNT, Fault, Incident, Pace, PlannedFault, Script, Step, TRANSFER_ERROR,
};
use cam_recorder_images::ImagePool;
use cam_recorder_model::CameraName::{self, Camera1, Camera2, Camera3};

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
    recorder.begin_capture(START);
    let report = loop {
        if let FromCameras::Counters(_, report) = recorder.receive().unwrap() {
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

/// Takes readings until there are `wanted`, and gives back all slots meanwhile.
fn pulse_readings(recorder: &mut Recorder, pool: &ImagePool, wanted: usize) -> Vec<PulseReading> {
    let mut readings = Vec::new();
    while readings.len() < wanted {
        match recorder.receive().unwrap() {
            FromCameras::Pulses(_, reading) => readings.push(reading),
            FromCameras::Group(_, group) => {
                drop(accept(pool, group));
                recorder.grant(pool);
            }
            FromCameras::Started(_, Ok(_))
            | FromCameras::Counters(..)
            | FromCameras::LinkErrors(..) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    readings
}

/// A comparison with the images needs them at every part of a period, and must know
/// between which two times the count was right.
#[test]
fn the_pulses_are_read_at_their_own_interval_while_they_come() {
    let interval = Duration::from_micros(3090);
    let slow = Fault::Slow(Duration::from_millis(400));
    let mut recorder = Recorder::start(Script {
        pace: Pace::RealTime,
        faults: vec![PlannedFault::new(Step::StopTriggers, slow)],
        ..Script::default()
    });
    let start = StartCapture {
        pulse_reading_interval: interval,
        ..START
    };
    let begin = MonotonicNanos::now();
    let pool = recorder.capture(&request(2), 20, start);
    let readings = pulse_readings(&mut recorder, &pool, 60);
    assert!(readings[59].began.since(begin) >= 59 * interval);
    let mut parts = [0; 5];
    for pair in readings.windows(2) {
        assert!(pair[0].began <= pair[0].ended && pair[0].ended <= pair[1].began);
        // At 200 Hz.
        let part = pair[0].began.since(readings[0].began).as_nanos() % 5_000_000;
        parts[part as usize / 1_000_000] += 1;
    }
    assert!(parts.iter().all(|&readings| readings > 0), "{parts:?}");

    // Between the end of one reading and the beginning of another come no more pulses
    // than between their counts, and the other way round no fewer.
    let count = |reading: &PulseReading| {
        let count = reading.count.clone().unwrap() as u16;
        f64::from(count.wrapping_sub(FIRST_PULSE_COUNT as u16))
    };
    let first = readings.iter().find(|reading| count(reading) > 0.0);
    let (first, last) = (first.unwrap(), &readings[59]);
    let pulses = count(last) - count(first);
    let at_least = 200.0 * last.began.since(first.ended).as_secs_f64();
    let at_most = 200.0 * last.ended.since(first.began).as_secs_f64();
    assert!(pulses > at_least - 1.0 && pulses < at_most + 1.0);

    // None begins once the pulses are being stopped, which takes a hundred intervals.
    let asked = MonotonicNanos::now();
    recorder.send(ToCameras::Stop(STOP));
    let mut late = 0;
    loop {
        match recorder.receive().unwrap() {
            FromCameras::Pulses(_, reading) => late += u32::from(reading.began > asked),
            FromCameras::Group(_, group) => {
                drop(accept(&pool, group));
                recorder.grant(&pool);
            }
            FromCameras::Stopped(_, end) => break assert!(end.unwrap().boundaries.settled()),
            _ => {}
        }
    }
    assert!(late < 50, "{late}");
}

/// How many readings arrive until the process answers this request.
fn readings_until(
    recorder: &mut Recorder,
    request: ToCameras,
    is_answer: fn(&FromCameras) -> bool,
) -> usize {
    recorder.send(request);
    let messages = std::iter::from_fn(|| recorder.receive());
    let before = messages.take_while(|message| !is_answer(message));
    before
        .filter(|message| matches!(message, FromCameras::Pulses(..)))
        .count()
}

/// The pulses stop at a fault, and the recorder may take long until it asks for the end.
#[test]
fn the_pulses_are_not_read_after_a_fault() {
    let bad = Incident::CorruptImage {
        camera: Camera2,
        pulse: 15,
    };
    let mut recorder = Recorder::start(Script {
        incidents: vec![bad],
        ..Script::default()
    });
    let pool = recorder.capture(&request(2), 7, START);
    let mut has_started = false;
    loop {
        match recorder.next() {
            FromCameras::Fault(..) => break,
            FromCameras::Group(_, group) => drop(accept(&pool, group)),
            FromCameras::Started(_, result) => has_started = result.is_ok(),
            other => panic!("unexpected {other:?}"),
        }
        if has_started {
            recorder.grant(&pool);
        }
    }
    std::thread::sleep(15 * START.pulse_reading_interval);
    let readings = readings_until(&mut recorder, ToCameras::ReturnPool, |message| {
        matches!(message, FromCameras::PoolReturned { .. })
    });
    // One can have been under way.
    assert!(readings <= 1, "{readings}");
}

/// Reads and gives back all groups until the answer to a stop that all threads have obeyed.
fn stopped(recorder: &mut Recorder, pool: &ImagePool) -> CaptureEnd {
    loop {
        match recorder.receive().unwrap() {
            FromCameras::Stopped(_, end) => {
                let end = end.unwrap();
                assert_eq!(end.acquisition_stopped, Ok(()));
                return end;
            }
            FromCameras::Group(_, group) => {
                drop(accept(pool, group));
                recorder.grant(pool);
            }
            FromCameras::Started(_, Ok(_))
            | FromCameras::Counters(..)
            | FromCameras::Pulses(..) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// The transfers from one camera take longer and longer, up to four periods, and then as long
/// as before. For a while this looks as if it answered only some of the pulses.
fn growing_delays() -> impl Iterator<Item = Incident> {
    (1_u64..=16).map(|pulse| Incident::LateImage {
        camera: Camera1,
        pulse,
        by: Duration::from_millis((5 * (pulse - 1)).min(20).min(2 * (16 - pulse))),
    })
}

/// It would look as if it belonged to the next capture.
#[test]
fn a_slow_reading_of_the_pulses_holds_up_nothing_and_stays_in_its_capture() {
    let by = Duration::from_secs(3);
    let mut recorder = Recorder::start(Script {
        pace: Pace::RealTime,
        incidents: growing_delays()
            .chain([Incident::SlowPulseCount { by }])
            .collect(),
        ..Script::default()
    });
    let pool = recorder.capture(&request(2), 128, START);
    recorder.group(&pool);
    // The first reading begins within some milliseconds.
    std::thread::sleep(Duration::from_millis(200));
    let begin = Instant::now();
    recorder.send(ToCameras::Stop(SHORT_STOP));
    stopped(&mut recorder, &pool);
    assert!(begin.elapsed() < by / 3, "{:?}", begin.elapsed());

    recorder.grant(&pool);
    let second = MonotonicNanos::now();
    recorder.begin_capture(START);
    let readings = pulse_readings(&mut recorder, &pool, 1);
    assert!(readings[0].began > second);
}

#[test]
fn a_slow_reading_of_the_front_input_says_nothing_after_its_capture() {
    let slow = Duration::from_secs(2);
    let bench = Bench::new();
    let step = Step::ReadFrontInput;
    let mut recorder = Recorder::start(Script {
        faults: vec![PlannedFault::new(step, Fault::Slow(slow)).times(1)],
        ..bench.script()
    });
    let start = StartCapture {
        watch_front_input: true,
        ..START
    };
    let pool = recorder.capture(&request(2), 6, start);
    bench.wait_for_board("the reading", |board| {
        board.pulses_running && board.has_begun(step)
    });
    recorder.send(ToCameras::Stop(SHORT_STOP));
    // Fails with a sample, which cannot come before the call has returned.
    stopped(&mut recorder, &pool);
    std::thread::sleep(slow);
    assert_eq!(recorder.until_now(), []);
}

/// A transfer that takes long shows nowhere, so the counts look final before it ends.
#[test]
fn images_that_are_still_on_their_way_are_not_lost() {
    let bench = Bench::new();
    let late = [Camera1, Camera2].map(|camera| Incident::LateImage {
        camera,
        pulse: 1,
        by: Duration::from_millis(250),
    });
    let slow = Fault::Slow(Duration::from_millis(350));
    let mut recorder = Recorder::start(Script {
        pace: Pace::RealTime,
        incidents: late.into(),
        faults: vec![PlannedFault::new(Step::StopAcquisition, slow)],
        ..bench.script()
    });
    let pool = recorder.capture(&request(2), 100, START);
    bench.wait_for_board("pulses", |board| board.pulses_running);
    std::thread::sleep(Duration::from_millis(30));
    recorder.send(ToCameras::Stop(STOP));
    let end = loop {
        match recorder.next() {
            FromCameras::Stopped(_, end) => break end.unwrap(),
            FromCameras::Group(_, group) => drop(accept(&pool, group)),
            FromCameras::Started(_, Ok(_)) => {}
            other => panic!("unexpected {other:?}"),
        }
    };
    assert!(end.boundaries.settled() && pulses(&end) > 0);
    for (camera, counted) in &end.boundaries.later.cameras {
        // The buffers of the driver last for 150 ms, and a slow start alone can take that long.
        let lost = end.lost[camera].clone().unwrap();
        assert!(counted.received > 0);
        assert_eq!(counted.received + lost, pulses(&end));
    }
}

/// The first stop has read its counts already when the call fails, so no fault is sent.
#[test]
fn a_failed_image_without_a_number_is_uncertain_also_after_a_stop() {
    let bench = Bench::new();
    let step = Step::WaitImage {
        camera: Camera1,
        taken: 1,
    };
    let long = Fault::Slow(Duration::from_millis(1500));
    let faults = [long, Fault::Fail("no buffer".to_owned())];
    let mut recorder = Recorder::start(Script {
        faults: faults.map(|fault| PlannedFault::new(step, fault)).into(),
        ..bench.script()
    });
    let pool = recorder.default_capture(&request(2));
    bench.wait_for_board("the call", |board| board.has_begun(step));
    recorder.send(ToCameras::Stop(SHORT_STOP));
    let given_up = loop {
        match recorder.next() {
            FromCameras::Stopped(_, end) => break end.unwrap(),
            FromCameras::Group(_, group) => drop(accept(&pool, group)),
            FromCameras::Started(_, Ok(_)) => {}
            other => panic!("unexpected {other:?}"),
        }
    };
    assert!(given_up.acquisition_stopped.is_err());
    std::thread::sleep(Duration::from_secs(1));
    let (_, end) = stop(&mut recorder, &pool);
    assert_eq!(end.acquisition_stopped, Ok(()));
    assert!(!end.boundaries.is_complete, "{end:?}");
}

/// The counter has made a whole turn then, so missing images can look like none.
#[test]
fn equal_numbers_are_no_reason_to_stop_early_once_the_counter_can_have_wrapped() {
    let mut recorder = Recorder::start(Script::default());
    // Here a pulse comes only when somebody waits for it. The process knows only the rate.
    let mut fast = request(2);
    fast.hardware.frame_rate_hz = 100_000.0;
    let pool = recorder.default_capture(&fast);
    recorder.group(&pool);
    std::thread::sleep(Duration::from_millis(700));
    let begin = Instant::now();
    let (_, end) = stop(&mut recorder, &pool);
    assert!(begin.elapsed() >= QuietBoundaries::LATEST_IMAGE);
    assert!(end.boundaries.settled());
    assert_eq!(
        end.boundaries.later.cameras[&Camera1].received,
        pulses(&end)
    );
}

/// All images are there while that is still certain, and the last reading comes after it.
#[test]
fn a_complete_capture_settles_also_if_the_counter_can_have_wrapped_during_the_stop() {
    let slow = Fault::Slow(Duration::from_millis(150));
    let mut recorder = Recorder::start(Script {
        faults: vec![PlannedFault::new(Step::ReadCounters, slow)],
        ..Script::default()
    });
    // The time for 65,000 pulses is 650 ms.
    let mut fast = request(2);
    fast.hardware.frame_rate_hz = 100_000.0;
    let pool = recorder.default_capture(&fast);
    take_seven(&mut recorder, &pool);
    std::thread::sleep(Duration::from_millis(400));
    let (_, end) = stop(&mut recorder, &pool);
    assert!(end.boundaries.settled(), "{end:?}");
}

/// An image that comes while the counts are being read is not among them. The time for it is
/// over only for a reading that began after that.
#[test]
fn an_image_that_comes_during_the_last_reading_is_not_overlooked() {
    let late = [Camera1, Camera2].map(|camera| Incident::LateImage {
        camera,
        pulse: 1,
        by: Duration::from_millis(450),
    });
    let bench = Bench::new();
    // The last reading begins about 370 ms after the stop and takes 175 ms.
    let slow = Fault::Slow(Duration::from_millis(175));
    let step = Step::ReadLostImages { camera: Camera1 };
    let mut recorder = Recorder::start(Script {
        pace: Pace::RealTime,
        incidents: late.into(),
        faults: vec![PlannedFault::new(step, slow)],
        ..bench.script()
    });
    let pool = recorder.capture(&request(2), 100, START);
    bench.wait_for_board("pulses", |board| board.pulses_running);
    std::thread::sleep(Duration::from_millis(20));
    recorder.send(ToCameras::Stop(SHORT_STOP));
    let end = stopped(&mut recorder, &pool);
    let received = end.boundaries.later.cameras[&Camera1].received;
    assert!(
        !end.boundaries.settled() || received == pulses(&end),
        "{end:?}"
    );
}

/// A camera that skips pulses makes each stop a little longer, but the counts are final
/// long before the limit. An image that the driver lost has answered its pulse.
#[test]
fn a_stop_waits_only_for_a_missing_image_and_not_for_long() {
    let (camera, pulse) = (Camera2, 9);
    let skipped = Incident::SkippedPulse { camera, pulse };
    // With only one, an image of the other camera would wait for its partner.
    let lost = [Camera1, Camera2].map(|camera| Incident::LostImage { camera, pulse });
    let latest = QuietBoundaries::LATEST_IMAGE;
    for (incidents, missing, waits) in [
        (vec![], 0, false),
        (lost.into(), 1, false),
        (vec![skipped], 1, true),
    ] {
        let mut recorder = Recorder::start(Script {
            incidents,
            ..Script::default()
        });
        let pool = recorder.default_capture(&request(2));
        for _ in 0..12 {
            recorder.group(&pool);
        }
        let begin = Instant::now();
        // One more group than the other camera has images for would be a fault.
        recorder.send(ToCameras::Stop(STOP));
        let end = loop {
            match recorder.next() {
                FromCameras::Stopped(_, end) => break end.unwrap(),
                FromCameras::Group(_, group) => {
                    drop(accept(&pool, group));
                    recorder.grant(&pool);
                }
                FromCameras::Started(_, Ok(_)) => {}
                FromCameras::Fault(..) if missing > 0 => {}
                other => panic!("unexpected {other:?}"),
            }
        };
        let took = begin.elapsed();
        assert_eq!(took >= latest, waits, "{took:?}");
        assert!(took < STOP.limit / 2, "{took:?}");
        assert!(end.boundaries.is_complete && end.boundaries.is_none_on_its_way);
        let received = end.boundaries.later.cameras[&Camera2].received;
        assert_eq!(received + missing, pulses(&end));
    }
}

/// The cameras still run then, so nothing else may begin.
#[test]
fn an_acquisition_that_does_not_stop_can_be_stopped_again() {
    let read = fail_second_reading(Camera1);
    let fail = Fault::Fail("still acquiring".to_owned());
    let mut recorder = Recorder::start(Script {
        faults: vec![
            PlannedFault::new(Step::StopAcquisition, fail).times(1),
            read,
        ],
        ..Script::default()
    });
    let pool = recorder.default_capture(&request(2));
    recorder.group(&pool);
    let (_, first) = stop(&mut recorder, &pool);
    assert!(first.acquisition_stopped.is_err());
    assert!(first.boundaries.is_none_on_its_way);
    let errors = link_errors(&mut recorder);
    assert_eq!(errors.len(), 2);
    assert!(
        errors
            .values()
            .all(|result| matches!(result, Err(CameraError::NotPossibleNow(_))))
    );
    let refused = |text: &str| Err(CameraError::NotPossibleNow(text.to_owned()));
    recorder.begin_capture(START);
    let running = refused("a capture is running already");
    assert_eq!(
        recorder.next(),
        FromCameras::Started(2, running.map(|()| unreachable!()))
    );
    recorder.send(ToCameras::ReturnPool);
    let running = refused("a capture is running");
    let returned = FromCameras::PoolReturned {
        handover: Some(1),
        result: running,
    };
    assert_eq!(recorder.next(), returned);

    let (_, second) = stop(&mut recorder, &pool);
    assert_eq!(second.acquisition_stopped, Ok(()));
    // Only now may the second reading begin.
    assert_second_reading(&mut recorder, Camera1);
    assert_eq!(
        (second.boundaries, second.lost),
        (first.boundaries, first.lost)
    );
    recorder.begin_capture(START);
    assert_eq!(numbers(&recorder.group(&pool).0.frames), [1, 1]);
    close(recorder);
}

/// The driver may have forgotten its counts when it was asked to stop, so they are not read
/// again. Here a second reading would call them settled, which the first one could not.
#[test]
fn another_stop_repeats_the_last_counts() {
    let bench = Bench::new();
    let skipped = Incident::SkippedPulse {
        camera: Camera1,
        pulse: 2,
    };
    let fail = Fault::Fail("still acquiring".to_owned());
    let mut recorder = Recorder::start(Script {
        incidents: vec![skipped],
        faults: vec![
            PlannedFault::new(Step::StopAcquisition, fail).times(1),
            fail_second_reading(Camera1),
        ],
        ..bench.script()
    });
    let pool = recorder.default_capture(&request(1));
    for _ in 0..3 {
        recorder.group(&pool);
    }
    let before_stop = Instant::now();
    recorder.send(ToCameras::Stop(SHORT_STOP));
    let first = loop {
        match recorder.next() {
            FromCameras::Stopped(_, end) => break end.unwrap(),
            FromCameras::Group(_, group) => {
                drop(accept(&pool, group));
                recorder.grant(&pool);
            }
            FromCameras::Started(_, Ok(_)) => {}
            other => panic!("unexpected {other:?}"),
        }
    };
    assert!(first.boundaries.is_complete && !first.boundaries.settled());
    let (_, second) = stop(&mut recorder, &pool);
    let stopped = CaptureEnd {
        acquisition_stopped: Ok(()),
        ..first
    };
    assert_eq!(second, stopped);
    // A successful retry still has the first stop's unproven transfer.
    assert!(!second.boundaries.is_none_on_its_way);
    check_delayed_restart(&bench, recorder, pool, before_stop);
}

/// Nobody can ask for a stop of a capture that did not start.
#[test]
fn an_acquisition_that_runs_on_after_a_failed_start_is_stopped_by_the_next_one() {
    let fail = |step| PlannedFault::new(step, Fault::Fail("busy".to_owned())).times(1);
    let mut recorder = Recorder::start(Script {
        faults: vec![fail(Step::StartTriggers), fail(Step::StopAcquisition)],
        ..Script::default()
    });
    let pool = recorder.default_capture(&request(2));
    let error = CameraError::Failed("busy, and then busy".to_owned());
    assert_eq!(recorder.next(), FromCameras::Started(1, Err(error)));
    recorder.begin_capture(START);
    recorder.group(&pool);
    close(recorder);
}

/// A fault of the old capture could otherwise be taken for one of the new capture.
#[test]
fn a_start_before_the_answer_to_a_stop_is_refused() {
    let bench = Bench::new();
    let slow = Fault::Slow(Duration::from_millis(300));
    let mut recorder = Recorder::start(Script {
        faults: vec![PlannedFault::new(Step::StopAcquisition, slow)],
        ..bench.script()
    });
    let pool = recorder.default_capture(&request(2));
    recorder.group(&pool);
    recorder.send(ToCameras::Stop(STOP));
    bench.wait_for_board("the stop", |board| board.has_begun(Step::StopAcquisition));
    recorder.begin_capture(START);
    stopped(&mut recorder, &pool);
    let answer = recorder.next();
    let FromCameras::Started(2, Err(CameraError::NotPossibleNow(_))) = answer else {
        panic!("unexpected {answer:?}");
    };
    let starts = bench.board().log;
    let starts = starts.iter().filter(|line| *line == "pulses on");
    assert_eq!(starts.count(), 1);
    // Afterwards it is possible.
    recorder.begin_capture(START);
    recorder.group(&pool);
    close(recorder);
}

/// The images go on while a reading takes long, and the reading says how long.
#[test]
fn no_image_waits_for_a_reading_of_the_pulses() {
    let slow = Duration::from_millis(400);
    let mut recorder = Recorder::start(Script {
        // Delay the periodic readings during capture, after the startup checks.
        incidents: vec![Incident::SlowPulseCount { by: slow }],
        ..Script::default()
    });
    let pool = recorder.capture(&request(2), 6, START);
    let mut groups = 0;
    let reading = loop {
        match recorder.receive().unwrap() {
            FromCameras::Pulses(_, reading) => break reading,
            FromCameras::Started(_, Err(error)) => panic!("{error}"),
            FromCameras::Group(_, group) => {
                drop(accept(&pool, group));
                recorder.grant(&pool);
                groups += 1;
            }
            _ => {}
        }
    };
    assert!(reading.ended.since(reading.began) >= slow);
    assert!(groups > 6, "{groups}");
}

/// What follows the answer to a stop.
fn link_errors(
    recorder: &mut Recorder,
) -> BTreeMap<CameraName, Result<Vec<LinkErrorRise>, CameraError>> {
    match recorder.receive().unwrap() {
        FromCameras::LinkErrors(_, errors) => errors,
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn local_pulses_can_start_before_a_delayed_foreign_clock() {
    let mut recorder = Recorder::start(Script {
        pace: Pace::RealTime,
        incidents: vec![
            Incident::DelayedForeignPulses {
                by: Duration::from_secs(5),
            },
            // This must not affect the quiet readings before or after capture.
            Incident::NoPulseCount,
        ],
        ..Script::default()
    });
    let pool = recorder.default_capture(&request(1));
    recorder.group(&pool);
    assert!(pulse_readings(&mut recorder, &pool, 1)[0].count.is_err());
    let (_, end) = stop(&mut recorder, &pool);
    assert!(end.boundaries.settled());
    assert!(pulses(&end) > 0);
    assert!(link_errors(&mut recorder)[&Camera1].is_ok());
    close(recorder);
}

/// The baseline consumes the first call. The second call leaves a trace
/// even if its answer is discarded.
fn fail_second_reading(camera: CameraName) -> PlannedFault {
    let step = Step::ReadLinkErrors { camera };
    PlannedFault::new(step, Fault::Fail("second reading".into()))
        .after(1)
        .times(1)
}

fn assert_second_reading(recorder: &mut Recorder, camera: CameraName) {
    let errors = link_errors(recorder);
    assert_eq!(errors[&camera], Err(CameraError::failed("second reading")));
}

/// The values themselves are higher for the camera without errors.
#[test]
fn the_errors_that_a_camera_counts_are_given_for_each_capture() {
    let bad = Incident::LinkErrors {
        camera: Camera1,
        per_pulse: 3,
    };
    let mut recorder = Recorder::start(Script {
        incidents: vec![bad],
        ..Script::default()
    });
    let rise = |errors| {
        Ok(vec![LinkErrorRise {
            counter: "SimulatedErrors".to_owned(),
            errors: Ok(errors),
        }])
    };
    let pool = recorder.capture(&request(2), 6, START);
    let mut before = FIRST_PULSE_COUNT as u16;
    for attempt in 1..=2 {
        recorder.group(&pool);
        let (_, end) = stop(&mut recorder, &pool);
        // Otherwise no trigger would have crossed the bad connection.
        let count = end.boundaries.later.pulse_count.clone().unwrap() as u16;
        let pulses = u64::from(count.wrapping_sub(before));
        assert!(pulses > 0);
        before = count;
        let expected = [(Camera1, rise(3 * pulses)), (Camera2, rise(0))];
        assert_eq!(
            recorder.receive().unwrap(),
            FromCameras::LinkErrors(attempt, expected.into())
        );
        assert!(end.boundaries.settled());
        recorder.grant(&pool);
        recorder.begin_capture(START);
    }
}

/// Unknown is not 0, and the recording is as good as without the counters.
#[test]
fn unknown_errors_of_a_connection_are_no_fault() {
    let step = Step::ReadLinkErrors { camera: Camera2 };
    let failing = PlannedFault::new(step, Fault::Fail("no answer".to_owned()));
    let mut recorder = Recorder::start(Script {
        faults: vec![failing],
        ..Script::default()
    });
    let pool = recorder.default_capture(&request(2));
    recorder.group(&pool);
    let (_, end) = stop(&mut recorder, &pool);
    let unknown = Err(CameraError::Failed("no answer".to_owned()));
    let errors = link_errors(&mut recorder);
    assert_eq!(errors[&Camera2], unknown);
    assert!(errors[&Camera1].is_ok() && end.boundaries.settled());
    assert_eq!(end.acquisition_stopped, Ok(()));
}

/// The commands to a camera could disturb what is still on its way.
fn stop_with_a_missing_image(bench: &Bench) -> (Recorder, ImagePool, Instant) {
    let skipped = Incident::SkippedPulse {
        camera: Camera1,
        pulse: 9,
    };
    let mut recorder = Recorder::start(Script {
        incidents: vec![skipped],
        faults: vec![fail_second_reading(Camera1)],
        ..bench.script()
    });
    let pool = recorder.default_capture(&request(1));
    for _ in 0..10 {
        recorder.group(&pool);
    }
    // It ends before anybody can know that the image of that pulse does not come.
    let before_stop = Instant::now();
    recorder.send(ToCameras::Stop(SHORT_STOP));
    let end = stopped(&mut recorder, &pool);
    assert!(!end.boundaries.is_none_on_its_way);
    let text = "pulses or images may still have been on their way";
    let unknown = Err(CameraError::NotPossibleNow(text.to_owned()));
    assert_eq!(link_errors(&mut recorder), [(Camera1, unknown)].into());
    (recorder, pool, before_stop)
}

#[test]
fn no_errors_are_read_while_an_image_may_still_come() {
    let bench = Bench::new();
    let (recorder, pool, before_stop) = stop_with_a_missing_image(&bench);
    check_delayed_restart(&bench, recorder, pool, before_stop);
}

fn check_delayed_restart(
    bench: &Bench,
    mut recorder: Recorder,
    pool: ImagePool,
    before_stop: Instant,
) {
    recorder.grant(&pool);
    recorder.begin_capture(START);

    // Check the calls themselves. Delaying the Start reply would not
    // protect a transfer from an early link counter read.
    let read = Step::ReadLinkErrors { camera: Camera1 };
    bench.wait_for_board("the next acquisition", |board| {
        board.calls(Step::StartAcquisition) == 2
    });
    assert!(before_stop.elapsed() >= QuietBoundaries::LATEST_IMAGE);
    bench.wait_for_board("the new link baseline", |board| board.calls(read) == 2);
    recorder.group(&pool);
    let (_, end) = stop(&mut recorder, &pool);
    assert!(end.boundaries.settled());
    assert_second_reading(&mut recorder, Camera1);
    close(recorder);
}

#[test]
fn a_stop_while_waiting_for_the_previous_transfer_cancels_the_restart() {
    let bench = Bench::new();
    let (mut recorder, pool, _) = stop_with_a_missing_image(&bench);
    recorder.grant(&pool);
    recorder.begin_capture(START);
    recorder.send(ToCameras::Stop(SHORT_STOP));
    assert!(matches!(
        recorder.next(),
        FromCameras::Started(2, Err(CameraError::NotPossibleNow(_)))
    ));
    assert!(matches!(
        recorder.next(),
        FromCameras::Stopped(2, Err(CameraError::NotPossibleNow(_)))
    ));
    close(recorder);
    let board = bench.board();
    assert_eq!(board.calls(Step::StartAcquisition), 1);
    assert_eq!(board.calls(Step::ReadLinkErrors { camera: Camera1 }), 1);
}

#[test]
fn close_cancels_the_restart_before_a_new_link_reading() {
    let bench = Bench::new();
    let (mut recorder, pool, before_stop) = stop_with_a_missing_image(&bench);
    recorder.grant(&pool);
    recorder.begin_capture(START);
    close(recorder);
    assert!(before_stop.elapsed() >= QuietBoundaries::LATEST_IMAGE);
    let board = bench.board();
    assert_eq!(board.calls(Step::StartAcquisition), 1);
    assert_eq!(board.calls(Step::ReadLinkErrors { camera: Camera1 }), 1);
}

#[test]
fn a_stop_without_a_pulse_count_cannot_rule_out_an_image_in_transit() {
    let bench = Bench::new();
    let failure = Fault::Fail("pulse count unavailable".into());
    let mut recorder = Recorder::start(Script {
        pace: Pace::RealTime,
        faults: vec![
            // Leave room for startup to repeat stale queue surveys.
            PlannedFault::new(Step::ReadPulseCount, failure).after(15),
            fail_second_reading(Camera1),
        ],
        ..bench.script()
    });
    let pool = recorder.default_capture(&request(1));
    // The baseline succeeds. Wait for the fault to persist into every
    // reading at Stop, independently of how many the baseline needed.
    let readings = pulse_readings(&mut recorder, &pool, 16);
    assert!(readings.last().unwrap().count.is_err());
    recorder.send(ToCameras::Stop(SHORT_STOP));
    let end = stopped(&mut recorder, &pool);
    assert_eq!(end.triggers_stopped, Ok(()));
    assert_eq!(
        end.boundaries.later.pulse_count,
        Err(CameraError::failed("pulse count unavailable"))
    );
    assert!(!end.boundaries.is_none_on_its_way);
    assert!(!end.boundaries.settled());
    let errors = link_errors(&mut recorder);
    assert!(matches!(
        errors[&Camera1],
        Err(CameraError::NotPossibleNow(_))
    ));
    // Only the pre-acquisition reading can have touched the camera.
    assert_eq!(
        bench
            .board()
            .calls(Step::ReadLinkErrors { camera: Camera1 }),
        1
    );
    close(recorder);
}

/// After a fault the state of the connections is of most interest, and the counts can then
/// be uncertain for good.
#[test]
fn the_errors_of_the_connections_are_read_after_a_fault() {
    let step = Step::WaitImage {
        camera: Camera1,
        taken: 5,
    };
    let fail = Fault::Fail("no buffer".to_owned());
    let mut recorder = Recorder::start(Script {
        faults: vec![PlannedFault::new(step, fail)],
        ..Script::default()
    });
    let pool = recorder.capture(&request(2), 5, START);
    recorder.wait_until_started();
    recorder.grant(&pool);
    while !matches!(recorder.next(), FromCameras::Fault(..)) {}
    let (_, end) = stop(&mut recorder, &pool);
    assert!(!end.boundaries.settled());
    let errors = link_errors(&mut recorder);
    assert!(errors.values().all(Result::is_ok), "{errors:?}");
}

/// The recorder would end a process that is late with the counts, and they would be lost.
#[test]
fn the_counts_of_a_stop_do_not_wait_for_the_errors_of_the_connections() {
    let slow = Duration::from_millis(1700);
    let step = Step::ReadLinkErrors { camera: Camera1 };
    // Before the first pulses and after the first stop.
    let slow_twice = PlannedFault::new(step, Fault::Slow(slow)).times(2);
    let mut recorder = Recorder::start(Script {
        faults: vec![slow_twice, fail_second_reading(Camera2)],
        ..Script::default()
    });
    let pool = recorder.default_capture(&request(2));
    recorder.group(&pool);
    let begin = Instant::now();
    let (_, end) = stop(&mut recorder, &pool);
    assert!(begin.elapsed() < slow / 2, "{:?}", begin.elapsed());
    assert!(end.boundaries.settled());
    // An acknowledgement does not wait for them either.
    recorder.raise_acknowledgement(Duration::from_millis(100));
    let raised = recorder.receive().unwrap();
    assert!(matches!(raised, FromCameras::AcknowledgementRaised(Ok(_))));
    let lowered = recorder.receive().unwrap();
    assert!(matches!(
        lowered,
        FromCameras::AcknowledgementLowered(Ok(_))
    ));
    let errors = link_errors(&mut recorder);
    let took = begin.elapsed();
    assert!(took >= LINK_ERRORS_LIMIT && took < slow, "{took:?}");
    // The reading of the other camera did not begin.
    let text = "the camera did not give its counters in time";
    let unknown = || Err(CameraError::Failed(text.to_owned()));
    assert_eq!(
        errors,
        [Camera1, Camera2].map(|camera| (camera, unknown())).into()
    );

    // The next pulses wait until the reading has ended.
    recorder.grant(&pool);
    recorder.begin_capture(START);
    recorder.group(&pool);
    assert!(begin.elapsed() >= slow, "{:?}", begin.elapsed());
    stop(&mut recorder, &pool);
    // The second call must have been the new baseline. A late call after
    // the previous stop would have consumed the failure instead.
    assert_second_reading(&mut recorder, Camera2);
    close(recorder);
}

/// The recording is complete, and nobody else has its counts.
#[test]
fn a_crash_while_the_errors_of_the_connections_are_read_does_not_lose_the_counts_of_the_stop() {
    let step = Step::ReadLinkErrors { camera: Camera1 };
    // The first reading is before the pulses.
    let crash = PlannedFault::new(step, Fault::Crash).after(1);
    let mut recorder = Recorder::start_with_little_room(Script {
        pace: Pace::RealTime,
        faults: vec![crash],
        ..Script::default()
    });
    let _pool = recorder.capture(&request(2), 200, START);
    recorder.wait_until_started();
    // Many groups wait in the process, and the counts come after them.
    std::thread::sleep(Duration::from_millis(200));
    recorder.send(ToCameras::Stop(STOP));
    std::thread::sleep(Duration::from_millis(300));
    let messages = recorder.until_end();
    let ends = messages.into_iter().filter_map(|message| match message {
        FromCameras::Stopped(_, end) => Some(end.unwrap()),
        _ => None,
    });
    let ends: Vec<_> = ends.collect();
    assert_eq!(ends.len(), 1);
    assert!(ends[0].boundaries.settled());
    assert_eq!(recorder.wait().signal(), Some(6));
}

#[test]
fn a_pulse_count_that_cannot_be_read_is_reported_with_its_reason() {
    let mut recorder = Recorder::start(Script {
        incidents: vec![Incident::NoPulseCount],
        ..Script::default()
    });
    let pool = recorder.default_capture(&request(2));
    for reading in pulse_readings(&mut recorder, &pool, 3) {
        let error = reading.count.unwrap_err().to_string();
        assert_eq!(error, "the counter cannot be read now");
    }
    // It is no fault.
    assert!(stop(&mut recorder, &pool).1.boundaries.settled());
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

/// The answer to the start.
fn started(recorder: &mut Recorder, pool: &ImagePool) -> CaptureStart {
    loop {
        match recorder.next() {
            FromCameras::Group(_, group) => {
                drop(accept(pool, group));
                recorder.grant(pool);
            }
            FromCameras::Started(_, start) => return start.unwrap(),
            other => panic!("unexpected {other:?}"),
        }
    }
}

#[test]
fn a_start_waits_only_for_the_first_image_of_every_camera() {
    let late_first = Incident::LateImage {
        camera: Camera2,
        pulse: 1,
        by: Duration::from_millis(60),
    };
    for incidents in [growing_delays().collect(), vec![late_first]] {
        let mut recorder = Recorder::start(Script {
            pace: Pace::RealTime,
            incidents,
            ..Script::default()
        });
        let pool = recorder.default_capture(&request(2));
        assert!(started(&mut recorder, &pool).has_first_images);
        // The late images that follow are no reason to end the capture either.
        for _ in 0..20 {
            recorder.group(&pool);
        }
        assert!(stop(&mut recorder, &pool).1.boundaries.settled());
    }
}

#[test]
fn a_start_tells_that_the_first_images_have_not_come_in_time() {
    for (silent, text) in [
        (vec![Camera1, Camera2], "no camera delivered an image"),
        (vec![Camera2], "camera2 delivered no image"),
    ] {
        let silent = silent.into_iter().map(|camera| Incident::Silent {
            camera,
            from_pulse: 1,
        });
        let mut recorder = Recorder::start(Script {
            pace: Pace::RealTime,
            incidents: silent.collect(),
            ..Script::default()
        });
        let pool = recorder.default_capture(&request(2));
        assert!(!started(&mut recorder, &pool).has_first_images);
        let error = loop {
            match recorder.next() {
                // It has the image of the other camera.
                FromCameras::Group(..) => {}
                FromCameras::Fault(_, fault) => break fault.error().to_string(),
                other => panic!("unexpected {other:?}"),
            }
        };
        assert!(error.contains(text), "{error}");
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
                FromCameras::Stopped(_, end) => break end.unwrap(),
                FromCameras::Started(_, Ok(_)) => {}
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
            FromCameras::Group(_, group) => {
                let frames = accept(&pool, group).0.frames;
                for (count, camera) in delivered.iter_mut().zip([Camera1, Camera2]) {
                    let frame = frames.get(&camera);
                    *count += u64::from(matches!(frame, Some(Frame::Delivered(_))));
                }
            }
            FromCameras::Stopped(_, end) => return (delivered, end.unwrap()),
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

/// The capture finds out later that nobody waits for its group any more. Its images are
/// in the counts then, and its slot is free for the next capture.
#[test]
fn a_capture_that_was_given_up_loses_neither_an_image_nor_its_slot() {
    let (camera, pulse) = (Camera1, 1);
    for (step, in_hand) in [
        (Step::TakeImage { camera, pulse }, [1, 0]),
        (Step::ReleaseImage { camera, pulse }, [1, 1]),
    ] {
        let bench = Bench::new();
        let long = Fault::Slow(Duration::from_millis(1500));
        let mut recorder = Recorder::start(Script {
            faults: vec![PlannedFault::new(step, long)],
            ..bench.script()
        });
        let pool = recorder.capture(&request(2), 1, START);
        bench.wait_for_board("the call", |board| board.has_begun(step));
        // Fails with a group, which may follow neither of the two ends.
        let end = |recorder: &mut Recorder| {
            recorder.send(ToCameras::Stop(SHORT_STOP));
            loop {
                match recorder.next() {
                    FromCameras::Stopped(_, end) => return end.unwrap(),
                    FromCameras::Started(_, Ok(_)) => {}
                    other => panic!("unexpected {other:?}"),
                }
            }
        };
        let given_up = end(&mut recorder);
        assert!(given_up.acquisition_stopped.is_err());
        std::thread::sleep(Duration::from_secs(1));
        let ended = end(&mut recorder);
        assert_eq!(ended.acquisition_stopped, Ok(()));
        for (camera, in_hand) in [Camera1, Camera2].into_iter().zip(in_hand) {
            let count = &ended.boundaries.later.cameras[&camera];
            assert_eq!(count.received, 0);
            assert!(count.queued.clone().unwrap() >= in_hand, "{step:?}");
        }
        recorder.begin_capture(START);
        let (group, _) = recorder.group(&pool);
        assert_eq!(numbers(&group.frames), [1, 1]);
        close(recorder);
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
            FromCameras::Counters(_, report) => {
                let missing = |camera| report.cameras[&camera].trigger_acks_missing.clone();
                reports.push([Camera1, Camera2].map(missing));
            }
            FromCameras::Group(_, group) => {
                drop(accept(&pool, group));
                recorder.grant(&pool);
                groups += 1;
                if groups == pulse {
                    recorder.send(ToCameras::Stop(STOP));
                }
            }
            FromCameras::Stopped(_, end) => break assert!(end.unwrap().has_last_counters),
            FromCameras::Started(_, Err(error)) => panic!("{error}"),
            _ => {}
        }
    }
    let counts = |numbers: [u64; 2]| Some(numbers.map(CounterReading::Value));
    assert_eq!(reports.first().cloned(), counts([0, 0]));
    assert_eq!(reports.last().cloned(), counts([0, 1]));
}

/// The stop waits only until its limit for the board, but it says what is missing.
#[test]
fn a_stop_says_that_the_last_reading_of_the_counters_did_not_come() {
    let slow = Fault::Slow(Duration::from_millis(1400));
    let mut recorder = Recorder::start(Script {
        faults: vec![PlannedFault::new(Step::ReadCounters, slow)],
        ..Script::default()
    });
    let pool = recorder.default_capture(&request(1));
    recorder.group(&pool);
    recorder.send(ToCameras::Stop(SHORT_STOP));
    let end = stopped(&mut recorder, &pool);
    assert!(end.boundaries.settled() && !end.has_last_counters);
    assert_eq!(end.acquisition_stopped, Ok(()));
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
    let is_fault = |message: &FromCameras| matches!(message, FromCameras::Fault(..));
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
        if let FromCameras::Counters(_, report) = recorder.receive().unwrap() {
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
    let answer = FromCameras::Started(1, Err(CameraError::Failed(error)));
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
                FromCameras::Group(_, group) => break group,
                FromCameras::Started(_, Ok(_)) => {}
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

/// The comparison with the pulses needs the time when the image was taken, not when it
/// was copied.
#[test]
fn an_image_that_waits_for_a_slot_was_received_before() {
    let mut recorder = Recorder::start(Script::default());
    let pool = recorder.capture(&request(2), 1, START);
    let (_, held) = recorder.group(&pool);
    let wait = Duration::from_millis(200);
    std::thread::sleep(wait);
    drop(held);
    recorder.grant(&pool);
    let group = loop {
        match recorder.next() {
            FromCameras::Group(_, group) => break group,
            FromCameras::Started(_, Ok(_)) => {}
            other => panic!("unexpected {other:?}"),
        }
    };
    for frame in group.frames.values() {
        assert!(group.finished.since(facts(frame).received) >= wait / 2);
    }
}

/// The time of the last image would hide how long the others have waited.
#[test]
fn each_image_has_its_own_time_of_receipt() {
    let late = Duration::from_millis(200);
    let step = Step::TakeImage {
        camera: Camera2,
        pulse: 3,
    };
    let mut recorder = Recorder::start(Script {
        faults: vec![PlannedFault::new(step, Fault::Slow(late))],
        ..Script::default()
    });
    let pool = recorder.default_capture(&request(2));
    let third = (1..=3).map(|_| recorder.group(&pool).0).last().unwrap();
    let received = |camera| facts(&third.frames[&camera]).received;
    assert!(received(Camera2).since(received(Camera1)) >= late);
}

#[test]
fn the_readings_at_a_start_and_a_stop_are_the_quiet_time_apart() {
    let quiet = Duration::from_millis(120);
    let mut recorder = Recorder::start(Script::default());
    let begin = Instant::now();
    let start = StartCapture { quiet, ..START };
    let _pool = recorder.capture(&request(2), 4, start);
    recorder.wait_until_started();
    assert!(begin.elapsed() >= quiet);
    let begin = Instant::now();
    recorder.send(ToCameras::Stop(STOP));
    while !matches!(recorder.next(), FromCameras::Stopped(_, Ok(_))) {}
    assert!(begin.elapsed() >= quiet);
}

/// Until then the start can have an error instead. With six slots the seventh group waits for
/// one until the start was answered, so no image of the eighth is taken before that. A group
/// that fails needs no slot, so seven would not be enough to hold it back.
pub fn take_seven(recorder: &mut Recorder, pool: &ImagePool) {
    let mut before = 0;
    loop {
        match recorder.next() {
            FromCameras::Group(_, group) => drop(accept(pool, group)),
            FromCameras::Started(_, Ok(_)) => break,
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
        assert_eq!(end.boundaries.later.cameras[&camera].received, 8);
    }
}

/// The pulse was answered, so nothing is missing. A recording from before would otherwise
/// look incomplete.
#[test]
fn the_last_counts_contain_an_image_that_cannot_be_used() {
    let (camera, pulse) = (Camera2, 15);
    for incident in [
        Incident::CorruptImage { camera, pulse },
        Incident::ShortImage { camera, pulse },
    ] {
        let mut recorder = Recorder::start(Script {
            pace: Pace::RealTime,
            incidents: vec![incident],
            ..Script::default()
        });
        let pool = recorder.default_capture(&request(2));
        take_seven(&mut recorder, &pool);
        for _ in 8..=pulse {
            recorder.group(&pool);
        }
        recorder.fault();
        let (_, end) = stop(&mut recorder, &pool);
        for (camera, counted) in &end.boundaries.later.cameras {
            assert_eq!(counted.received, 15, "{camera}");
            let known = counted.received + counted.queued.clone().unwrap();
            assert_eq!(known, pulses(&end), "{camera}");
        }
    }
}

/// The driver does not say whether such an error was an image. If the camera has skipped a
/// pulse before, counting it makes the counts agree although one image is missing.
#[test]
fn counts_with_a_failed_image_without_a_number_are_not_settled() {
    let (camera, pulse, taken) = (Camera1, 4, 8);
    let fail = Fault::Fail("no buffer".to_owned());
    let mut recorder = Recorder::start(Script {
        incidents: vec![Incident::SkippedPulse { camera, pulse }],
        faults: vec![PlannedFault::new(Step::WaitImage { camera, taken }, fail)],
        ..Script::default()
    });
    let pool = recorder.capture(&request(2), 7, START);
    let mut has_started = false;
    let fault = loop {
        match recorder.next() {
            FromCameras::Fault(_, fault) => break fault,
            FromCameras::Group(_, group) => drop(accept(&pool, group)),
            FromCameras::Started(_, result) => has_started = result.is_ok(),
            other => panic!("unexpected {other:?}"),
        }
        if has_started {
            recorder.grant(&pool);
        }
    };
    let numbers: Vec<_> = fault
        .images()
        .map(|(of, image)| (of, image.number))
        .collect();
    assert_eq!(numbers, [(camera, None)]);
    let begin = Instant::now();
    let (_, end) = stop(&mut recorder, &pool);
    // The counts agree, but the failed call may not have been an image.
    let elapsed = begin.elapsed();
    assert!(elapsed >= Duration::from_millis(500), "{elapsed:?}");
    assert!(end.boundaries.is_none_on_its_way);
    // Waiting any longer would not make them any more certain.
    assert!(elapsed < STOP.limit / 2, "{elapsed:?}");
    for counted in end.boundaries.later.cameras.values() {
        assert_eq!(counted.received, pulses(&end));
        assert_eq!(counted.queued, Ok(0));
    }
    assert!(!end.boundaries.settled());
    close(recorder);
}

/// Nothing but the counts says when a failed image came, so each one is in a message.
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
    for stops_first in [true, false] {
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
        let fault = if stops_first {
            std::thread::sleep(limit);
            recorder.send(ToCameras::Stop(SHORT_STOP));
            recorder.fault()
        } else {
            let fault = recorder.fault();
            recorder.send(ToCameras::Stop(SHORT_STOP));
            fault
        };
        let missing = "camera2 delivered no image within 40 ms after the others";
        assert_eq!(fault.error().to_string(), missing);
        let FromCameras::Stopped(_, Ok(end)) = recorder.next() else {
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
    let too_often = StartCapture {
        pulse_reading_interval: Duration::from_micros(999),
        ..start(shortest)
    };
    for (start, name) in [
        (
            too_often,
            "a time of 999µs between two readings of the pulses ",
        ),
        (start(too_short), "a quiet time of "),
        (short_limit, "a limit for a group of "),
    ] {
        recorder.begin_capture(start);
        let FromCameras::Started(_, Err(error)) = recorder.next() else {
            panic!("it was accepted");
        };
        let error = error.to_string();
        assert!(
            error.starts_with(name) && error.contains("is too short"),
            "{error}"
        );
    }
    recorder.begin_capture(start(shortest));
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
    recorder.begin_capture(StartCapture {
        group_limit: opened.shortest_group_limit(),
        quiet: opened.shortest_quiet(),
        ..START
    });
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
