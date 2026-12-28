//! Healthy processes that take long, with the limits of a recorder.

use std::{
    thread,
    time::{Duration, Instant},
};

use cam_recorder_camera_process::READING_LIMIT;
use cam_recorder_camera_protocol::{CameraError, ExitReason, Frame, StartCapture, StopCapture};
use cam_recorder_camera_simulation::{Fault, Incident, PlannedFault, Script, Step};
use cam_recorder_camera_supervisor::{
    CameraProcess, End, Event, Exit, Failure, Limits, Operation, Outputs, Supervisor,
};
use cam_recorder_model::CameraName::{Camera1, Camera2};

use crate::{
    session::{capture, group, long_limits, next, short_limits, simulated, started},
    support::{Bench, PATIENCE, START, STOP, request},
};

fn slow(step: Step, seconds: u64) -> Vec<PlannedFault> {
    let slow = Fault::Slow(Duration::from_secs(seconds));
    vec![PlannedFault::new(step, slow)]
}

/// Runs a test with the default limits.
fn with(script: impl FnOnce(Script) -> Script, test: impl FnOnce(CameraProcess<'_>)) {
    let bench = Bench::new();
    let program = simulated(script(bench.script()));
    let mut supervisor = bench.supervisor(program, Limits::default());
    test(supervisor.start().unwrap());
}

fn assert_ends_well(process: CameraProcess<'_>) {
    let end = process.finish();
    assert_eq!((end.failure, end.outputs), (None, Outputs::Safe));
}

/// The recorder may write and verify files for minutes. An answer that arrives
/// meanwhile, or the counters after a fault, must not look as if it hangs.
#[test]
fn a_recorder_that_is_busy_long_after_a_capture_is_alive() {
    let busy = READING_LIMIT + Duration::from_secs(3);
    let after_a_stop = move || {
        with(std::convert::identity, |mut process| {
            capture(&mut process, &request(2), 4, START).unwrap();
            group(&mut process).unwrap();
            process.stop_capture(STOP).unwrap();
            while !matches!(next(&mut process).unwrap(), Event::Stopped(Ok(_))) {}
            process
                .pulse_acknowledgement(Duration::from_millis(500))
                .unwrap();
            thread::sleep(busy);
            let raised = next(&mut process).unwrap();
            assert!(matches!(raised, Event::AcknowledgementRaised(Ok(_))));
            let lowered = next(&mut process).unwrap();
            assert!(matches!(lowered, Event::AcknowledgementLowered(Ok(_))));
            assert_ends_well(process);
        });
    };
    let after_a_fault = move || {
        let silent = |script| Script {
            incidents: vec![Incident::Silent {
                camera: Camera2,
                from_pulse: 2,
            }],
            ..script
        };
        with(silent, |mut process| {
            capture(&mut process, &request(2), 4, START).unwrap();
            started(&mut process).unwrap();
            while !matches!(next(&mut process).unwrap(), Event::Fault(_)) {}
            thread::sleep(busy);
            process.stop_capture(STOP).unwrap();
            while !matches!(next(&mut process).unwrap(), Event::Stopped(Ok(_))) {}
            assert_ends_well(process);
        });
    };
    let other = thread::spawn(after_a_fault);
    after_a_stop();
    other.join().unwrap();
}

/// The answer waits behind samples that nobody has read.
#[test]
fn a_recorder_that_pauses_does_not_blame_the_process() {
    let flutter = |script| Script {
        front_input_flutter: Some(Duration::from_micros(200)),
        ..script
    };
    with(flutter, |mut process| {
        let start = StartCapture {
            watch_front_input: true,
            ..START
        };
        capture(&mut process, &request(2), 40, start).unwrap();
        started(&mut process).unwrap();
        process
            .pulse_acknowledgement(Duration::from_millis(1500))
            .unwrap();
        while !matches!(
            next(&mut process).unwrap(),
            Event::AcknowledgementRaised(Ok(_))
        ) {}
        thread::sleep(Duration::from_secs(5));
        while !matches!(
            next(&mut process).unwrap(),
            Event::AcknowledgementLowered(Ok(_))
        ) {}
        assert_ends_well(process);
    });
}

/// It takes far longer until it reads the answer than the process had for it.
#[test]
fn an_answer_that_waits_here_counts_also_for_a_recorder_that_reads_slowly() {
    let bench = Bench::new();
    let limits = Limits {
        acknowledgement: Duration::from_millis(300),
        ..Limits::default()
    };
    let mut supervisor = bench.supervisor(simulated(bench.script()), limits);
    let mut process = supervisor.start().unwrap();
    capture(&mut process, &request(2), 4, START).unwrap();
    group(&mut process).unwrap();
    // In this time the pulses are read about twenty times.
    let length = Duration::from_millis(400);
    process.pulse_acknowledgement(length).unwrap();
    thread::sleep(2 * length);
    let begin = Instant::now();
    loop {
        match process.next(Instant::now()).unwrap() {
            Some(Event::AcknowledgementLowered(Ok(_))) => break,
            _ => thread::sleep(Duration::from_millis(100)),
        }
    }
    assert!(begin.elapsed() > Duration::from_secs(1));
    assert_ends_well(process);
}

#[test]
fn closing_during_a_capture_may_take_its_whole_time() {
    let script = |script| Script {
        faults: slow(Step::Close, 3),
        ..script
    };
    with(script, |mut process| {
        capture(&mut process, &request(2), 4, START).unwrap();
        group(&mut process).unwrap();
        // Groups are waiting, and more arrive during the close.
        thread::sleep(Duration::from_millis(100));
        assert_ends_well(process);
    });
}

#[test]
fn closing_waits_for_an_opening() {
    let script = |script| Script {
        faults: slow(Step::Open, 7),
        ..script
    };
    with(script, |mut process| {
        process.open(request(2)).unwrap();
        assert_ends_well(process);
    });
}

#[test]
fn a_start_may_take_its_whole_time_while_leases_hold_all_slots() {
    let script = |script| Script {
        faults: slow(Step::StartTriggers, 3),
        ..script
    };
    with(script, |mut process| {
        capture(&mut process, &request(2), 2, START).unwrap();
        let held = [group(&mut process).unwrap(), group(&mut process).unwrap()];
        process.stop_capture(STOP).unwrap();
        while !matches!(next(&mut process).unwrap(), Event::Stopped(Ok(_))) {}
        process.start_capture(START).unwrap();
        let event = next(&mut process).unwrap();
        assert!(matches!(event, Event::Started(Ok(_))), "{event:?}");
        drop(held);
        group(&mut process).unwrap();
        assert_ends_well(process);
    });
}

/// The cameras start one after the other.
#[test]
fn a_start_may_take_longer_with_more_cameras() {
    let limits = Limits {
        start: Duration::ZERO,
        start_camera: Duration::from_secs(2),
        ..long_limits()
    };
    for (cameras, seconds, works) in [(2, 3, true), (1, 3, false)] {
        let bench = Bench::new();
        let script = Script {
            faults: slow(Step::StartAcquisition, seconds),
            ..bench.script()
        };
        let mut supervisor = bench.supervisor(simulated(script), limits.clone());
        let mut process = supervisor.start().unwrap();
        capture(&mut process, &request(cameras), 4, START).unwrap();
        let first = group(&mut process);
        assert_eq!(first.is_ok(), works, "{first:?}");
        drop(first);
        assert_eq!(process.finish().failure.is_none(), works);
    }
}

/// The process waits for the last camera as long as it was asked to, and then its
/// report names the silent one.
#[test]
fn a_long_limit_for_a_group_ends_in_a_report_of_the_process() {
    let script = |script| Script {
        incidents: vec![Incident::Silent {
            camera: Camera2,
            from_pulse: 3,
        }],
        ..script
    };
    with(script, |mut process| {
        let start = StartCapture {
            group_limit: Duration::from_secs(3),
            ..START
        };
        capture(&mut process, &request(2), 4, start).unwrap();
        group(&mut process).unwrap();
        group(&mut process).unwrap();
        let last = group(&mut process).unwrap();
        assert!(matches!(last.frames[&Camera1], Frame::Delivered(_)));
        assert_eq!(last.frames[&Camera2], Frame::Missing);
        let event = next(&mut process).unwrap();
        let Event::Fault(fault) = event else {
            panic!("unexpected {event:?}");
        };
        let text = fault.error().to_string();
        assert!(text.starts_with("camera2 delivered no image"), "{text}");
        assert_ends_well(process);
    });
}

/// The process is healthy, so it stays alive and its counts tell what happened.
#[test]
fn silence_of_all_cameras_is_a_report_of_the_process() {
    let bench = Bench::new();
    let silent = [Camera1, Camera2].map(|camera| Incident::Silent {
        camera,
        from_pulse: 3,
    });
    let script = Script {
        incidents: silent.into(),
        ..bench.script()
    };
    let limits = Limits {
        group: Duration::ZERO,
        ..Limits::default()
    };
    let mut supervisor = bench.supervisor(simulated(script), limits);
    let mut process = supervisor.start().unwrap();
    let start = StartCapture {
        group_limit: Duration::from_millis(400),
        ..START
    };
    capture(&mut process, &request(2), 4, start).unwrap();
    group(&mut process).unwrap();
    group(&mut process).unwrap();
    let fault = loop {
        match next(&mut process).unwrap() {
            Event::Fault(fault) => break fault,
            Event::Started(Ok(_)) => {}
            other => panic!("unexpected {other:?}"),
        }
    };
    assert_eq!(
        fault.error().to_string(),
        "no camera delivered an image within 400 ms"
    );
    process.stop_capture(STOP).unwrap();
    let event = next(&mut process).unwrap();
    let Event::Stopped(Ok(end)) = event else {
        panic!("unexpected {event:?}");
    };
    assert_eq!(end.boundaries.later.cameras[&Camera2].received, 2);
    assert_ends_well(process);
}

#[test]
fn a_hang_is_noticed_after_a_start_that_was_refused() {
    let hang = |script| Script {
        faults: vec![PlannedFault::new(
            Step::TakeImage {
                camera: Camera1,
                pulse: 9,
            },
            Fault::Hang,
        )],
        ..script
    };
    with(hang, |mut process| {
        capture(&mut process, &request(2), 4, START).unwrap();
        started(&mut process).unwrap();
        process.start_capture(START).unwrap();
        let begin = Instant::now();
        let mut refused = false;
        let failure = loop {
            match next(&mut process) {
                Ok(Event::Started(Err(_))) => refused = true,
                Ok(event) => assert!(matches!(event, Event::Group(_)), "{event:?}"),
                Err(failure) => break failure,
            }
        };
        assert!(refused);
        assert_eq!(failure, Failure::TimedOut(Operation::DeliverGroup));
        assert!(begin.elapsed() < Duration::from_secs(10));
        process.finish();
    });
}

/// The process waits between its readings as long as it was asked to at the start.
#[test]
fn a_stop_may_take_the_quiet_time_of_its_start() {
    let bench = Bench::new();
    let limits = Limits {
        stop: Duration::from_secs(1),
        ..Limits::default()
    };
    let mut supervisor = bench.supervisor(simulated(bench.script()), limits);
    let mut process = supervisor.start().unwrap();
    let start = StartCapture {
        quiet: Duration::from_millis(1500),
        ..START
    };
    capture(&mut process, &request(2), 4, start).unwrap();
    started(&mut process).unwrap();
    // The times of a start that is refused are not those of the capture.
    process.start_capture(START).unwrap();
    while !matches!(next(&mut process).unwrap(), Event::Started(Err(_))) {}
    let limit = Duration::from_millis(100);
    process.stop_capture(StopCapture { limit }).unwrap();
    while !matches!(next(&mut process).unwrap(), Event::Stopped(Ok(_))) {}
    assert_ends_well(process);
}

/// The process waits for an image that is being taken, which here waits for a slot itself.
#[test]
fn a_stop_may_take_two_quiet_times_more_while_leases_hold_all_slots() {
    let bench = Bench::new();
    let limits = Limits {
        stop: Duration::from_millis(500),
        ..Limits::default()
    };
    let mut supervisor = bench.supervisor(simulated(bench.script()), limits);
    let mut process = supervisor.start().unwrap();
    let quiet = Duration::from_secs(2);
    capture(
        &mut process,
        &request(2),
        2,
        StartCapture { quiet, ..START },
    )
    .unwrap();
    let held = [group(&mut process).unwrap(), group(&mut process).unwrap()];
    process.stop_capture(StopCapture { limit: quiet }).unwrap();
    while !matches!(next(&mut process).unwrap(), Event::Stopped(Ok(_))) {}
    drop(held);
    assert_ends_well(process);
}

/// A recorder that does not stay here for long still has to notice a hang. The time for it
/// begins with the last group.
#[test]
fn a_hang_is_noticed_however_rarely_the_recorder_looks() {
    let tests = [100, 700].map(|pause| {
        thread::spawn(move || {
            let step = Step::TakeImage {
                camera: Camera1,
                pulse: 9,
            };
            let hang = |script| Script {
                faults: vec![PlannedFault::new(step, Fault::Hang)],
                ..script
            };
            with(hang, |mut process| {
                capture(&mut process, &request(2), 4, START).unwrap();
                let mut last = Instant::now();
                let failure = loop {
                    match process.next(Instant::now()) {
                        // Nothing would hang after a start that was refused.
                        Ok(Some(Event::Started(started))) => drop(started.unwrap()),
                        Ok(Some(Event::Group(_))) => last = Instant::now(),
                        Ok(Some(_)) => {}
                        Ok(None) => thread::sleep(Duration::from_millis(pause)),
                        Err(failure) => break failure,
                    }
                    assert!(last.elapsed() < Duration::from_secs(9), "{pause} ms");
                };
                assert_eq!(failure, Failure::TimedOut(Operation::DeliverGroup));
            });
        })
    });
    for test in tests {
        test.join().unwrap();
    }
}

/// Its times are not those of the capture that has to stop.
#[test]
fn a_refused_start_does_not_make_a_stop_longer() {
    // The refusal arrives before or after the request to stop.
    for is_answered in [true, false] {
        let failure_after = stop_after_a_refused_start(is_answered);
        assert!(failure_after < Duration::from_secs(6), "{failure_after:?}");
    }
}

/// Returns when a stop that hangs is given up.
fn stop_after_a_refused_start(is_answered: bool) -> Duration {
    let bench = Bench::new();
    let limits = Limits {
        stop: Duration::from_secs(1),
        ..Limits::default()
    };
    let script = Script {
        faults: vec![PlannedFault::new(Step::StopAcquisition, Fault::Hang)],
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(script), limits);
    let mut process = supervisor.start().unwrap();
    capture(&mut process, &request(2), 4, START).unwrap();
    started(&mut process).unwrap();
    let long = StartCapture {
        quiet: Duration::from_secs(60),
        ..START
    };
    process.start_capture(long).unwrap();
    while is_answered && !matches!(next(&mut process).unwrap(), Event::Started(Err(_))) {}
    let limit = Duration::from_millis(100);
    process.stop_capture(StopCapture { limit }).unwrap();
    let begin = Instant::now();
    let failure = loop {
        if let Err(failure) = next(&mut process) {
            break failure;
        }
    };
    assert_eq!(failure, Failure::TimedOut(Operation::Stop));
    begin.elapsed()
}

/// They only hint at a bad cable, and the counts of the recording must not be lost for them.
#[test]
fn cameras_that_are_slow_to_give_their_errors_do_not_end_the_process() {
    let bench = Bench::new();
    let step = Step::ReadLinkErrors { camera: Camera1 };
    let script = Script {
        faults: slow(step, 3),
        ..bench.script()
    };
    let limits = Limits {
        stop: Duration::from_secs(1),
        ..long_limits()
    };
    let mut supervisor = bench.supervisor(simulated(script), limits);
    let mut process = supervisor.start().unwrap();
    capture(&mut process, &request(1), 6, START).unwrap();
    let limit = Duration::from_millis(300);
    stop_before_late_link_read(&mut process, StopCapture { limit });
    let end = process.finish();
    assert_eq!((end.failure, end.outputs), (None, Outputs::Safe));
    assert_eq!(end.exit, Exit::Reason(ExitReason::Finished));
    assert_eq!(end.release.unwrap().released, Ok(()));
    let board = bench.board();
    assert!(board.is_safe() && board.closed);
}

/// A slow diagnostic must not cost the final counts, even if the process
/// cannot be closed afterwards.
fn stop_before_late_link_read(process: &mut CameraProcess<'_>, stop: StopCapture) {
    group(process).unwrap();
    let mut groups = 1;
    process.stop_capture(stop).unwrap();
    let end = loop {
        match next(process).unwrap() {
            Event::Stopped(end) => break end.unwrap(),
            Event::Group(_) => groups += 1,
            Event::Started(Ok(_)) => {}
            other => panic!("unexpected {other:?}"),
        }
    };
    assert!(end.triggers_stopped.is_ok() && end.acquisition_stopped.is_ok());
    assert!(end.has_last_counters && end.boundaries.settled());
    assert_eq!(end.boundaries.later.cameras[&Camera1].received, groups);
    let errors = loop {
        match process.next(Instant::now() + PATIENCE).unwrap() {
            Some(Event::LinkErrors(errors)) => break errors,
            Some(Event::Counters(_) | Event::Pulses(_)) => {}
            other => panic!("unexpected {other:?}"),
        }
    };
    let timeout = CameraError::Failed("the camera did not give its counters in time".into());
    assert_eq!(errors[&Camera1], Err(timeout));
}

const LINK_READ: Step = Step::ReadLinkErrors { camera: Camera1 };

fn slow_link_read(bench: &Bench, after: u32) -> Supervisor {
    let script = Script {
        faults: vec![PlannedFault::new(LINK_READ, Fault::Slow(PATIENCE)).after(after)],
        ..bench.script()
    };
    bench.supervisor(simulated(script), short_limits())
}

fn check_timeout(bench: &Bench, supervisor: &mut Supervisor, end: End, operation: Operation) {
    assert_eq!(end.failure, Some(Failure::TimedOut(operation)));
    assert_eq!(end.exit, Exit::Signal(9));
    assert_eq!(end.outputs, Outputs::Unknown);
    assert_eq!(end.release, None);
    let cleanup = supervisor.settle().unwrap();
    assert_eq!(cleanup.launch.as_ref(), Some(&end.launch));
    assert!(cleanup.is_complete(), "{cleanup:?}");
    assert!(bench.board().is_safe());
}

#[test]
fn the_first_link_read_can_exhaust_the_start_limit_before_any_pulse() {
    let bench = Bench::new();
    let mut supervisor = slow_link_read(&bench, 0);
    let mut process = supervisor.start().unwrap();
    capture(&mut process, &request(1), 6, START).unwrap();
    assert_eq!(
        next(&mut process).unwrap_err(),
        Failure::TimedOut(Operation::Start)
    );
    let end = process.finish();
    check_timeout(&bench, &mut supervisor, end, Operation::Start);
    let board = bench.board();
    assert_eq!(board.calls(LINK_READ), 1);
    assert!(!board.has_begun(Step::StartTriggers));
}

/// The link report has a limit, but the camera call itself cannot be
/// interrupted. Neither a new acquisition nor release can overtake it.
#[test]
fn a_link_read_after_stop_can_exhaust_the_close_or_restart_limit() {
    for operation in [Operation::Close, Operation::Start] {
        let bench = Bench::new();
        let mut supervisor = slow_link_read(&bench, 1);
        let mut process = supervisor.start().unwrap();
        capture(&mut process, &request(1), 6, START).unwrap();
        stop_before_late_link_read(&mut process, STOP);
        if operation == Operation::Start {
            process.start_capture(START).unwrap();
            assert_eq!(
                next(&mut process).unwrap_err(),
                Failure::TimedOut(operation)
            );
        }
        let end = process.finish();
        check_timeout(&bench, &mut supervisor, end, operation);
        let board = bench.board();
        assert_eq!(board.calls(LINK_READ), 2);
        assert!(!board.has_begun(Step::Close));
        assert_eq!(board.calls(Step::StartAcquisition), 1);
        assert_eq!(board.calls(Step::StartTriggers), 1);
    }
}
