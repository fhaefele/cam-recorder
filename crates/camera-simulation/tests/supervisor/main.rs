//! The supervisor with simulated cameras and with programs that break the rules.

mod discovery;
mod limits;
mod recorder;
mod rule_breaker;
mod session;
#[path = "../support/mod.rs"]
mod support;

use std::{
    fs,
    os::fd::AsRawFd,
    time::{Duration, Instant},
};

use cam_recorder_camera_process::READING_LIMIT;
use cam_recorder_camera_protocol::{
    CameraError, CounterReport, ExitReason, FromCameras, Hello, MonotonicNanos, ReleaseReport,
    StartCapture, SwitchError, Switched, VERSION, encode,
};
use cam_recorder_camera_simulation::{Fault, Pace, PlannedFault, Script, Step};
use cam_recorder_camera_supervisor::{
    CameraProcess, CameraProgram, Event, Exit, Failure, Limits, Operation, Outputs, RequestError,
    StartError, Supervisor,
};
use cam_recorder_model::CameraName::{Camera1, Camera2};
use proptest::prelude::*;
use rustix::{
    fs::OFlags,
    process::{Pid, Signal, kill_process},
};

use crate::{
    recorder::has_ended,
    session::{
        assert_group, capture, capture_into, group, groups, long_limits, next, open, shell,
        short_limits, simulated, started,
    },
    support::{Bench, PATIENCE, PROGRAM, QUIET, START, STOP, eventually, pool, request},
};

const FOREVER: Duration = Duration::from_secs(1000);

fn signal(process: &CameraProcess<'_>, signal: Signal) {
    let id = Pid::from_raw(process.id().try_into().unwrap()).unwrap();
    kill_process(id, signal).unwrap();
}

/// Returns when no thread of the process runs any more.
fn stop(process: &CameraProcess<'_>) {
    signal(process, Signal::STOP);
    let threads = format!("/proc/{}/task", process.id());
    eventually("the stop of all threads", || {
        let mut threads = fs::read_dir(&threads).unwrap();
        let has_stopped = |thread: std::io::Result<fs::DirEntry>| {
            let stat = fs::read_to_string(thread.unwrap().path().join("stat")).unwrap();
            stat.rsplit(") ").next().unwrap().starts_with('T')
        };
        threads.all(has_stopped).then_some(())
    });
}

/// Checks that the cleanup made the board safe.
fn assert_cleaned_up(bench: &Bench, supervisor: &mut Supervisor) {
    let clean_up = supervisor.settle().unwrap();
    assert!(clean_up.outputs_are_safe(), "{clean_up:?}");
    let board = bench.board();
    assert!(!board.pulses_running && !board.acknowledgement_high);
}

#[test]
fn a_missing_camera_with_a_safe_release_needs_no_cleanup() {
    let bench = Bench::new();
    let script = Script {
        absent: vec!["synthetic-2".into()],
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(script), long_limits());
    let mut process = supervisor.start().unwrap();
    process.open(request(2)).unwrap();
    assert!(matches!(
        next(&mut process).unwrap(),
        Event::Opened(Err(CameraError::CamerasMissing { .. }))
    ));
    let end = process.finish();
    assert_eq!(end.failure, None);
    assert_eq!(end.outputs, Outputs::Safe);
    assert!(end.release.unwrap().outputs_are_safe());
    assert!(supervisor.settle().is_none());
    assert!(!bench.board().has_begun(Step::CleanUp));
}

#[test]
fn a_rate_refusal_preserves_the_measurements_and_requires_release() {
    let bench = Bench::new();
    let script = Script {
        acquisition_limit_hz: Some((Camera1, 150.0)),
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(script), long_limits());
    let mut process = supervisor.start().unwrap();
    assert!(process.refusal().is_none());
    process.open(request(2)).unwrap();
    let Event::Opened(Err(error)) = next(&mut process).unwrap() else {
        panic!("the excessive rate was accepted");
    };
    assert!(error.to_string().contains("camera1 cannot deliver 200 Hz"));
    assert!(process.opened().is_none());
    let refusal = process.refusal().unwrap();
    assert_eq!(error, refusal.error);
    let measurements = refusal.readback.as_ref().unwrap();
    assert_eq!(measurements.applied.frame_rate_hz, 200.0);
    assert_eq!(
        measurements.cameras[&Camera1].highest_acquisition_rate_hz,
        150.0
    );
    assert_eq!(measurements.cameras[&Camera2].serial, "synthetic-2");
    assert_eq!(
        measurements.applied.cameras["synthetic-2"]
            .settings
            .exposure_time_us,
        301.0
    );
    assert!(measurements.board_hz.is_some());
    let end = process.finish();
    assert!(end.release.unwrap().outputs_are_safe());
    assert_eq!(end.outputs, Outputs::Safe);
    assert!(supervisor.settle().is_none());
    assert!(!bench.board().has_begun(Step::StartTriggers));
}

#[test]
fn retiring_the_image_pool_requires_a_confirmed_stop_and_no_leases() {
    for (stop, keep, fail_close) in [
        (true, false, false),
        (true, true, false),
        (false, false, false),
        (true, false, true),
    ] {
        let bench = Bench::new();
        let mut script = Script {
            pace: Pace::RealTime,
            ..bench.script()
        };
        if fail_close {
            script.faults.push(PlannedFault::new(
                Step::Close,
                Fault::Fail("release failed".into()),
            ));
        }
        let mut supervisor = bench.supervisor(simulated(script), long_limits());
        let mut process = supervisor.start().unwrap();
        capture(&mut process, &request(2), 128, START).unwrap();
        let first = keep.then_some(group(&mut process).unwrap());
        if stop {
            process.stop_capture(STOP).unwrap();
            loop {
                match next(&mut process).unwrap() {
                    Event::Started(Ok(_)) | Event::Group(_) => {}
                    Event::Stopped(Ok(_)) => break,
                    other => panic!("unexpected {other:?}"),
                }
            }
        }
        let end = process.finish_retiring_pool();
        assert_eq!(end.failure, None);
        assert_eq!(end.outputs, Outputs::Safe);
        assert_eq!(end.release.unwrap().released.is_err(), fail_close);
        assert_eq!(end.pool.is_none(), stop && !keep);
        if let Some(first) = first {
            assert_group(&first, 1);
            assert_eq!(end.pool.as_ref().unwrap().usage().retained, 1);
        }
        assert!(supervisor.settle().is_none());
    }
}

#[test]
fn a_session_with_two_pools_ends_as_asked() {
    let bench = Bench::new();
    let mut supervisor = bench.supervisor(simulated(bench.script()), long_limits());
    let mut process = supervisor.start().unwrap();
    let request = request(3);
    let opened = open(&mut process, &request).unwrap();
    let layout = request.slot_layout(&opened.applied).unwrap();
    let mut pulse = 0;
    for slots in [3, 9] {
        capture_into(&mut process, pool(layout.clone(), slots), START);
        let first = pulse;
        for number in 1..=20 {
            pulse += 1;
            let group = group(&mut process).unwrap();
            assert!(group.arrived >= group.finished);
            support::assert_images(
                &group.images,
                &group
                    .frames
                    .keys()
                    .map(|&camera| (camera, first + number))
                    .collect(),
            );
        }
        process.stop_capture(STOP).unwrap();
        loop {
            match next(&mut process).unwrap() {
                Event::Group(_) => pulse += 1,
                Event::Started(Ok(_)) => {}
                Event::Stopped(Ok(end)) => {
                    assert_eq!(
                        end.boundaries.later.cameras[&Camera1].received,
                        pulse - first
                    );
                    break;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        process.request_pool().unwrap();
        let Event::PoolReturned(Ok(pool)) = next(&mut process).unwrap() else {
            panic!("no pool");
        };
        assert_eq!(pool.usage().free, slots);
        pool.free().unwrap();
    }
    process.pulse_acknowledgement(QUIET).unwrap();
    assert!(matches!(
        next(&mut process),
        Ok(Event::AcknowledgementRaised(Ok(_)))
    ));
    assert!(matches!(
        next(&mut process),
        Ok(Event::AcknowledgementLowered(Ok(_)))
    ));
    let end = process.finish();
    assert_eq!(end.failure, None);
    assert_eq!(
        end.exit.to_string(),
        "the camera process ended because it finished"
    );
    assert_eq!(end.outputs, Outputs::Safe);
    assert!(supervisor.settle().is_none(), "nothing to clean up");
}

/// Acceptance: the frames received until then are kept, and nothing else is.
#[test]
fn killing_the_process_keeps_every_finished_group_and_the_pool() {
    let bench = Bench::new();
    let mut supervisor = bench.supervisor(simulated(bench.script()), long_limits());
    let mut process = supervisor.start().unwrap();
    let request = request(2);
    capture(&mut process, &request, 8, START).unwrap();
    let mut received = 0;
    let mut kept = Vec::new();
    // Every group arrives once and in order, whatever happens to the process.
    let mut receive = |group| {
        received += 1;
        assert_group(&group, received);
        if received <= 3 {
            kept.push(group);
        }
    };
    for _ in 0..3 {
        receive(group(&mut process).unwrap());
    }
    process.pulse_acknowledgement(FOREVER).unwrap();
    bench.wait_for_board("a high output", |board| board.acknowledgement_high);
    signal(&process, Signal::KILL);
    let failure = loop {
        match next(&mut process) {
            Ok(Event::Group(group)) => receive(group),
            Ok(_) => {}
            Err(failure) => break failure,
        }
    };
    assert_eq!(failure, Failure::Ended);
    assert_eq!(next(&mut process).unwrap_err(), Failure::Ended);
    let end = process.finish();
    assert_eq!(end.exit, Exit::Signal(9));
    assert_eq!(end.outputs, Outputs::Unknown);
    groups(end.events).for_each(receive);

    // The same pool serves the next process, while the old images stay.
    let pool = end.pool.unwrap();
    assert_eq!(pool.usage().granted, 0);
    assert_cleaned_up(&bench, &mut supervisor);
    let mut process = supervisor.start().unwrap();
    open(&mut process, &request).unwrap();
    capture_into(&mut process, pool, START);
    for pulse in 1..=20 {
        assert_group(&group(&mut process).unwrap(), pulse);
    }
    for (pulse, group) in (1..).zip(&kept) {
        assert_group(group, pulse);
    }
    assert_eq!(process.finish().outputs, Outputs::Safe);
}

/// Does everything that a session has, and returns the first failure.
fn whole_session(process: &mut CameraProcess<'_>) -> Result<(), Failure> {
    capture(process, &request(2), 4, START)?;
    for _ in 0..5 {
        group(process)?;
    }
    process.pulse_acknowledgement(QUIET).unwrap();
    while !matches!(next(process)?, Event::AcknowledgementLowered(Ok(_))) {}
    process.stop_capture(STOP).unwrap();
    while !matches!(next(process)?, Event::Stopped(Ok(_))) {}
    Ok(())
}

/// The steps in which only the recorder notices a hang.
const STEPS: [(Step, Operation); 7] = [
    (Step::Open, Operation::Open),
    (Step::StartAcquisition, Operation::Start),
    (Step::StartTriggers, Operation::Start),
    (
        Step::TakeImage {
            camera: Camera2,
            pulse: 3,
        },
        Operation::DeliverGroup,
    ),
    (Step::RaiseAcknowledgement, Operation::RaiseAcknowledgement),
    (Step::StopAcquisition, Operation::Stop),
    (Step::Close, Operation::Close),
];
/// The camera process limits these itself.
const SWITCHING_OFF: [(Step, Operation); 3] = [
    (Step::GroundTriggerOutput, Operation::Close),
    (Step::LowerAcknowledgement, Operation::LowerAcknowledgement),
    (Step::StopTriggers, Operation::Stop),
];

/// Runs a session for each step with this fault in it, all at the same time.
fn with_fault_at_each_step(
    steps: impl IntoIterator<Item = (Step, Operation)>,
    fault: Fault,
    limits: &Limits,
    check: fn(Operation, Option<Failure>, Exit),
) {
    let tests = steps.into_iter().map(|(step, operation)| {
        let (fault, limits) = (fault.clone(), limits.clone());
        std::thread::spawn(move || {
            let bench = Bench::new();
            let script = Script {
                faults: vec![PlannedFault::new(step, fault)],
                ..bench.script()
            };
            let mut supervisor = bench.supervisor(simulated(script), limits);
            let mut process = supervisor.start().unwrap();
            let failure = whole_session(&mut process).err();
            let id = process.id().to_string();
            let end = process.finish();
            let is_last = matches!(step, Step::GroundTriggerOutput | Step::Close);
            assert_eq!(failure.is_none(), is_last, "{step:?}");
            check(operation, end.failure, end.exit);
            assert!(has_ended(&id));
            assert_eq!(end.outputs, Outputs::Unknown, "{step:?}");
            assert_eq!(end.release, None);
            let pool = end.pool.map(|pool| pool.usage().granted);
            assert_eq!(pool, (step != Step::Open).then_some(0));
            assert_cleaned_up(&bench, &mut supervisor);
        })
    });
    for test in tests.collect::<Vec<_>>() {
        test.join().unwrap();
    }
}

/// Acceptance: a hanging call ends in a kill and an unknown state of the outputs.
#[test]
fn a_call_that_hangs_at_any_step_ends_in_a_kill() {
    let limits = short_limits();
    with_fault_at_each_step(STEPS, Fault::Hang, &limits, |operation, failure, exit| {
        assert_eq!(failure, Some(Failure::TimedOut(operation)));
        assert_eq!(exit, Exit::Signal(9));
    });
}

/// It does not need the recorder for that.
#[test]
fn a_process_that_cannot_switch_an_output_off_says_so_at_its_end() {
    let limits = long_limits();
    with_fault_at_each_step(SWITCHING_OFF, Fault::Hang, &limits, |_, failure, exit| {
        assert_eq!(failure, Some(Failure::Ended));
        assert_eq!(exit, Exit::Reason(ExitReason::OutputsUnknown));
    });
}

#[test]
fn a_crash_at_any_step_is_reported() {
    let (steps, limits) = (STEPS.into_iter().chain(SWITCHING_OFF), short_limits());
    with_fault_at_each_step(steps, Fault::Crash, &limits, |operation, failure, exit| {
        assert_eq!(failure, Some(Failure::Ended), "{operation:?}");
        assert_eq!(exit, Exit::Signal(6));
    });
}

/// The pulses are stopped then, but the other devices may still see a high level.
#[test]
fn an_output_for_the_pulses_that_is_not_at_ground_is_cleaned_up() {
    let bench = Bench::new();
    let step = Step::GroundTriggerOutput;
    let script = Script {
        faults: vec![PlannedFault::new(step, Fault::Fail("still high".into()))],
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(script), long_limits());
    let mut process = supervisor.start().unwrap();
    whole_session(&mut process).unwrap();
    let end = process.finish();
    assert_eq!(end.exit, Exit::Reason(ExitReason::OutputsUnknown));
    assert_eq!(end.outputs, Outputs::Unknown);
    let error = end.release.unwrap().triggers_stopped.unwrap_err();
    assert_eq!(error.to_string(), "still high");
    assert_cleaned_up(&bench, &mut supervisor);
}

#[test]
fn an_error_at_a_start_is_an_answer_and_the_session_goes_on() {
    let bench = Bench::new();
    let script = Script {
        faults: vec![PlannedFault::new(
            Step::StartTriggers,
            Fault::Fail("no pulses".to_owned()),
        )],
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(script), long_limits());
    let mut process = supervisor.start().unwrap();
    capture(&mut process, &request(2), 4, START).unwrap();
    let asked = process.open_request().cloned();
    assert_eq!(process.open(request(1)), Err(RequestError::AskedBefore));
    assert_eq!(process.open_request(), asked.as_ref());
    for _ in 0..2 {
        let event = next(&mut process).unwrap();
        let Event::Started(Err(CameraError::Failed(text))) = event else {
            panic!("unexpected {event:?}");
        };
        assert_eq!(text, "no pulses");
        process.start_capture(START).unwrap();
        assert_eq!(
            process.start_capture(START),
            Err(RequestError::NotAnsweredYet(Operation::Start))
        );
    }
    let end = process.finish();
    assert_eq!((end.failure, end.outputs), (None, Outputs::Safe));
}

#[test]
fn a_stopped_process_is_noticed_and_killed() {
    let bench = Bench::new();
    let mut supervisor = bench.supervisor(simulated(bench.script()), short_limits());
    let mut process = supervisor.start().unwrap();
    capture(&mut process, &request(2), 4, START).unwrap();
    started(&mut process).unwrap();
    stop(&process);
    let failure = loop {
        if let Err(failure) = next(&mut process) {
            break failure;
        }
    };
    assert_eq!(failure, Failure::TimedOut(Operation::DeliverGroup));
    let end = process.finish();
    assert_eq!((end.exit, end.outputs), (Exit::Signal(9), Outputs::Unknown));
    assert_cleaned_up(&bench, &mut supervisor);
}

#[test]
fn a_process_that_does_not_read_is_noticed_and_killed() {
    let bench = Bench::new();
    let limits = Limits {
        send: Duration::from_millis(100),
        ..long_limits()
    };
    let mut supervisor = bench.supervisor(simulated(bench.script()), limits);
    let mut process = supervisor.start().unwrap();
    open(&mut process, &request(2)).unwrap();
    // Every request to end this pulse is a message, until it has an answer.
    process.pulse_acknowledgement(FOREVER).unwrap();
    let raised = next(&mut process).unwrap();
    assert!(matches!(raised, Event::AcknowledgementRaised(Ok(_))));
    stop(&process);
    let failure = loop {
        process.lower_acknowledgement();
        if let Err(failure) = process.next(Instant::now()) {
            break failure;
        }
    };
    assert_eq!(failure, Failure::NotReading);
    let end = process.finish();
    assert_eq!((end.exit, end.outputs), (Exit::Signal(9), Outputs::Unknown));
    assert_cleaned_up(&bench, &mut supervisor);
}

#[test]
fn aborting_an_unanswered_open_preserves_its_cleanup_evidence() {
    let bench = Bench::new();
    let script = Script {
        faults: vec![PlannedFault::new(Step::Open, Fault::Hang)],
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(script), long_limits());
    let mut process = supervisor.start().unwrap();
    let launch = process.launch().clone();
    process.open(request(2)).unwrap();
    bench.wait_for_board("the open", |board| board.has_begun(Step::Open));

    let ended = process.abort();
    assert_eq!(ended.launch, launch);
    assert_eq!(ended.failure, None);
    assert_eq!(
        (ended.exit, ended.outputs),
        (Exit::Signal(9), Outputs::Unknown)
    );
    assert!(supervisor.recheck().is_err());
    let cleanup = supervisor.settle().unwrap();
    assert_eq!(cleanup.launch.as_ref(), Some(&launch));
    assert!(cleanup.is_complete(), "{cleanup:?}");
    assert!(bench.board().is_safe());
    supervisor.recheck().unwrap();
}

#[test]
fn a_process_that_opened_no_camera_needs_no_cleanup() {
    let bench = Bench::new();
    let mut supervisor = bench.supervisor(simulated(bench.script()), long_limits());
    for exit in [Exit::Reason(ExitReason::Finished), Exit::Signal(9)] {
        let process = supervisor.start().unwrap();
        if exit == Exit::Signal(9) {
            signal(&process, Signal::KILL);
        }
        let end = process.finish();
        assert_eq!((end.exit, end.outputs), (exit, Outputs::Untouched));
        assert!(supervisor.settle().is_none());
    }
}

#[test]
fn a_pulse_ends_once_and_only_then_the_next_one_begins() {
    let bench = Bench::new();
    let mut supervisor = bench.supervisor(simulated(bench.script()), long_limits());
    let mut process = supervisor.start().unwrap();
    open(&mut process, &request(2)).unwrap();
    // Without a pulse this asks for nothing.
    process.lower_acknowledgement();
    for _ in 0..3 {
        process.pulse_acknowledgement(FOREVER).unwrap();
        let event = next(&mut process).unwrap();
        assert!(matches!(event, Event::AcknowledgementRaised(Ok(_))));
        assert_eq!(
            process.pulse_acknowledgement(FOREVER),
            Err(RequestError::NotAnsweredYet(
                Operation::LowerAcknowledgement
            ))
        );
        process.lower_acknowledgement();
        process.lower_acknowledgement();
        let event = next(&mut process).unwrap();
        assert!(matches!(event, Event::AcknowledgementLowered(Ok(_))));
        process.lower_acknowledgement();
    }
    let end = process.finish();
    assert!(
        end.events
            .iter()
            .all(|event| matches!(event, Event::Counters(_) | Event::Pulses(_)))
    );
    assert_eq!((end.failure, end.outputs), (None, Outputs::Safe));
}

/// Nothing was raised, so nothing will be lowered.
#[test]
fn after_a_refused_acknowledgement_another_one_can_follow_at_once() {
    let bench = Bench::new();
    let mut supervisor = bench.supervisor(simulated(bench.script()), long_limits());
    let mut process = supervisor.start().unwrap();
    for _ in 0..2 {
        process.pulse_acknowledgement(FOREVER).unwrap();
        let event = next(&mut process).unwrap();
        let Event::AcknowledgementRaised(Err(SwitchError {
            error: CameraError::NotPossibleNow(_),
            timing: None,
        })) = event
        else {
            panic!("unexpected {event:?}");
        };
    }
    // The answer to this one can be ready after the last message of the process.
    process.pulse_acknowledgement(FOREVER).unwrap();
    let end = process.finish();
    assert_eq!((end.failure, end.outputs), (None, Outputs::Untouched));
}

/// Another one may have used the board without a request, too.
#[test]
fn only_a_process_that_keeps_the_rules_has_left_the_outputs_untouched() {
    let bench = Bench::new();
    let file = bench.path("messages");
    let hello = Hello::of_this_process().into_bytes().to_vec();
    let unasked = encode(FromCameras::PoolTaken { handover: 1 }).unwrap();
    for (messages, outputs) in [
        (hello.clone(), Outputs::Untouched),
        ([hello, unasked].concat(), Outputs::Unknown),
    ] {
        fs::write(&file, messages).unwrap();
        let mut supervisor = bench.supervisor(shell(r#"cat "$0" >&0"#, &file), long_limits());
        assert_eq!(supervisor.start().unwrap().finish().outputs, outputs);
    }
}

/// A thread of the supervisor reads all the time, which must not look as if the
/// recorder did.
#[test]
fn the_cameras_end_themselves_if_the_recorder_hangs() {
    let bench = Bench::new();
    let mut supervisor = bench.supervisor(simulated(bench.script()), long_limits());
    let mut process = supervisor.start().unwrap();
    capture(&mut process, &request(2), 4, START).unwrap();
    let first = group(&mut process).unwrap();
    process.pulse_acknowledgement(FOREVER).unwrap();
    bench.wait_for_board("a high output", |board| board.acknowledgement_high);
    // From here on the recorder does nothing.
    let id = process.id().to_string();
    let hung = Instant::now();
    eventually("the end of the camera process", || {
        has_ended(&id).then_some(())
    });
    assert!(hung.elapsed() + Duration::from_secs(1) >= READING_LIMIT);
    assert!(bench.board().is_safe());
    let end = process.finish();
    assert_eq!(end.exit, Exit::Reason(ExitReason::RecorderNotReading));
    assert_eq!(end.outputs, Outputs::Safe);
    // Everything that was finished before is still there.
    assert_group(&first, 1);
    let others: Vec<_> = groups(end.events).collect();
    assert_eq!(others.len(), 3);
    for (pulse, group) in (2..).zip(&others) {
        assert_group(group, pulse);
    }
}

/// The pulses can run before the answer to the start says so.
#[test]
fn the_cameras_end_themselves_if_the_recorder_hangs_during_a_start() {
    let bench = Bench::new();
    let hang = PlannedFault::new(Step::StartTriggers, Fault::Hang);
    let script = Script {
        faults: vec![hang.after_effect()],
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(script), long_limits());
    let mut process = supervisor.start().unwrap();
    capture(&mut process, &request(2), 4, START).unwrap();
    bench.wait_for_board("pulses", |board| board.pulses_running);
    // From here on the recorder does nothing.
    let id = process.id().to_string();
    eventually("the end of the camera process", || {
        has_ended(&id).then_some(())
    });
    assert!(!bench.board().pulses_running);
}

/// Until the answer to the stop, the recorder does not know that the pulses are off.
#[test]
fn the_cameras_end_themselves_if_the_recorder_hangs_during_a_stop() {
    let bench = Bench::new();
    let script = Script {
        faults: vec![PlannedFault::new(Step::StopAcquisition, Fault::Hang)],
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(script), long_limits());
    let mut process = supervisor.start().unwrap();
    capture(&mut process, &request(2), 40, START).unwrap();
    group(&mut process).unwrap();
    process.pulse_acknowledgement(FOREVER).unwrap();
    bench.wait_for_board("a high output", |board| board.acknowledgement_high);
    process.stop_capture(STOP).unwrap();
    bench.wait_for_board("the stop", |board| board.has_begun(Step::StopAcquisition));
    // From here on the recorder does nothing.
    let id = process.id().to_string();
    eventually("the end of the camera process", || {
        has_ended(&id).then_some(())
    });
    assert!(bench.board().is_safe());
    // The call that hangs keeps it from its usual end.
    let end = process.finish();
    assert_eq!(end.exit, Exit::Reason(ExitReason::Hung));
}

#[test]
fn a_recorder_that_is_busy_for_seconds_gets_everything_afterwards() {
    let bench = Bench::new();
    let script = Script {
        front_input_flutter: Some(Duration::from_micros(200)),
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(script), long_limits());
    let mut process = supervisor.start().unwrap();
    let start = StartCapture {
        watch_front_input: true,
        ..START
    };
    capture(&mut process, &request(2), 40, start).unwrap();
    std::thread::sleep(Duration::from_secs(3));
    let mut pulses = 1..=100;
    let mut last = MonotonicNanos(0);
    while !pulses.is_empty() {
        match next(&mut process).unwrap() {
            Event::Group(group) => assert_group(&group, pulses.next().unwrap()),
            Event::Input(samples) => {
                for sample in samples {
                    assert!(sample.at > last);
                    last = sample.at;
                }
            }
            Event::Started(Ok(_)) | Event::InputPaused { .. } => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(process.finish().outputs, Outputs::Safe);
}

#[test]
fn outputs_that_the_process_cannot_switch_off_are_cleaned_up() {
    let bench = Bench::new();
    let fault = Fault::Fail("stuck".to_owned());
    let script = Script {
        faults: vec![PlannedFault::new(Step::LowerAcknowledgement, fault)],
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(script), long_limits());
    let mut process = supervisor.start().unwrap();
    open(&mut process, &request(2)).unwrap();
    process.pulse_acknowledgement(QUIET).unwrap();
    let failure = loop {
        if let Err(failure) = next(&mut process) {
            break failure;
        }
    };
    assert_eq!(failure, Failure::Ended);
    let end = process.finish();
    assert_eq!(end.exit, Exit::Reason(ExitReason::OutputsUnknown));
    assert_eq!(end.outputs, Outputs::Unknown);
    assert_cleaned_up(&bench, &mut supervisor);
}

/// The report can be older than what the process noticed at its very end.
#[test]
fn the_exit_reason_counts_more_than_the_report() {
    let bench = Bench::new();
    let file = bench.path("messages");
    let hello = Hello::of_this_process().into_bytes();
    let safe = FromCameras::Closed(Some(ReleaseReport {
        triggers_stopped: Ok(()),
        acknowledgement_low: Ok(()),
        released: Ok(()),
    }));
    fs::write(&file, [&hello[..], &encode(safe).unwrap()].concat()).unwrap();
    for (reason, outputs) in [
        (ExitReason::Finished, Outputs::Safe),
        (ExitReason::OutputsUnknown, Outputs::Unknown),
    ] {
        let script = format!(r#"cat "$0" >&0; exit {}"#, reason.code());
        let mut supervisor = bench.supervisor(shell(&script, &file), long_limits());
        let end = supervisor.start().unwrap().finish();
        assert_eq!((end.exit, end.outputs), (Exit::Reason(reason), outputs));
        assert_eq!(supervisor.settle().is_some(), outputs == Outputs::Unknown);
    }
}

/// Nobody knows then in which state the outputs are.
#[test]
fn a_cleanup_that_contradicts_itself_has_not_made_the_outputs_safe() {
    let bench = Bench::new();
    let file = bench.path("messages");
    let hello = Hello::of_this_process().into_bytes();
    let report = |acknowledgement_low| {
        let report = ReleaseReport {
            triggers_stopped: Ok(()),
            acknowledgement_low,
            released: Ok(()),
        };
        encode(FromCameras::CleanedUp(report)).unwrap()
    };
    let safe = report(Ok(()));
    let unsafe_one = report(Err(CameraError::Failed("still high".to_owned())));
    let part = safe[..1].to_vec();
    let (finished, unknown) = (ExitReason::Finished, ExitReason::OutputsUnknown);
    for (messages, reason, is_safe) in [
        (vec![&safe], finished, true),
        (vec![&safe], unknown, false),
        (vec![&safe, &unsafe_one], finished, false),
        (vec![&safe, &safe], finished, false),
        (vec![&safe, &part], finished, false),
    ] {
        fs::write(&file, hello).unwrap();
        let cleaned: Vec<u8> = messages.into_iter().flatten().copied().collect();
        fs::write(bench.path("cleaned"), cleaned).unwrap();
        // The first process ends without a word about the outputs.
        let script = format!(
            r#"cat "$0" >&0; case "$1" in serve) exit {};; *) cat "$(dirname "$0")/cleaned" >&0; exit {};; esac"#,
            ExitReason::OutputsUnknown.code(),
            reason.code()
        );
        let mut supervisor = bench.supervisor(shell(&script, &file), long_limits());
        let process = supervisor.start().unwrap();
        let launch = process.launch().clone();
        let ended = process.finish();
        assert_eq!(ended.outputs, Outputs::Unknown);
        assert_eq!(ended.launch, launch);
        let end = supervisor.settle().unwrap();
        assert_eq!(end.launch, Some(launch));
        assert_eq!(end.outputs_are_safe(), is_safe, "{end:?}");
    }
}

#[test]
fn a_cleanup_must_finish_normally_in_time_even_after_reporting_safe_outputs() {
    let panic = ExitReason::Panicked;
    for (after_report, expected, released) in [
        (format!("exit {}", panic.code()), panic.to_string(), Ok(())),
        ("exec sleep 60".into(), "did not end in time".into(), Ok(())),
        (
            format!("exit {}", panic.code()),
            panic.to_string(),
            Err(CameraError::failed("still held")),
        ),
    ] {
        let bench = Bench::new();
        let file = bench.path("messages");
        fs::write(&file, Hello::of_this_process().into_bytes()).unwrap();
        let report = ReleaseReport {
            triggers_stopped: Ok(()),
            acknowledgement_low: Ok(()),
            released,
        };
        fs::write(
            bench.path("cleaned"),
            encode(FromCameras::CleanedUp(report.clone())).unwrap(),
        )
        .unwrap();
        let script = format!(
            r#"cat "$0" >&0; case "$1" in serve) exit {};; *) cat "$(dirname "$0")/cleaned" >&0; {after_report};; esac"#,
            ExitReason::OutputsUnknown.code(),
        );
        let limits = Limits {
            clean_up: Duration::from_secs(2),
            ..long_limits()
        };
        let mut supervisor = bench.supervisor(shell(&script, &file), limits);
        assert_eq!(
            supervisor.start().unwrap().finish().outputs,
            Outputs::Unknown
        );
        let end = supervisor.settle().unwrap();
        assert_eq!(end.report.as_ref().unwrap(), &report);
        assert!(end.outputs_are_safe() && !end.is_complete(), "{end:?}");
        assert!(
            end.exit_error.as_ref().unwrap().contains(&expected),
            "{end:?}"
        );
        assert!(supervisor.recheck().is_err());
    }
}

/// The process waits as long as the recorder needs its slots.
#[test]
fn leases_that_hold_all_slots_are_not_a_failure() {
    let bench = Bench::new();
    let limits = Limits {
        group: Duration::from_millis(300),
        ..long_limits()
    };
    let mut supervisor = bench.supervisor(simulated(bench.script()), limits);
    let mut process = supervisor.start().unwrap();
    let start = StartCapture {
        group_limit: Duration::from_millis(100),
        ..START
    };
    capture(&mut process, &request(2), 2, start).unwrap();
    let held = [group(&mut process).unwrap(), group(&mut process).unwrap()];
    let until = Instant::now() + Duration::from_millis(700);
    let mut waits = 0;
    while Instant::now() < until {
        match process.next(until).unwrap() {
            Some(Event::SlotWait) => waits += 1,
            None | Some(Event::Counters(_) | Event::Pulses(_) | Event::Started(Ok(_))) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(waits, 1);
    // Also if the recorder itself was busy for that long.
    std::thread::sleep(Duration::from_millis(700));
    drop(held);
    assert_group(&group(&mut process).unwrap(), 3);
}

/// The process reads nothing while it takes a large pool.
#[test]
fn a_process_that_takes_long_for_a_large_pool_is_healthy() {
    let bench = Bench::new();
    // So long takes a call that waits for the process.
    let send = Duration::from_secs(3);
    let limits = Limits {
        send,
        ..long_limits()
    };
    let mut supervisor = bench.supervisor(simulated(bench.script()), limits);
    let mut process = supervisor.start().unwrap();
    let request = request(2);
    let opened = open(&mut process, &request).unwrap();
    // Their grants do not fit into the socket.
    let pool = pool(request.slot_layout(&opened.applied).unwrap(), 20_000);
    signal(&process, Signal::STOP);
    let begin = Instant::now();
    process.hand_over(pool).unwrap();
    process.start_capture(START).unwrap();
    assert!(begin.elapsed() < send);
    let nothing = process.next(Instant::now() + Duration::from_millis(400));
    assert!(matches!(nothing, Ok(None)), "{nothing:?}");
    signal(&process, Signal::CONT);
    assert_group(&group(&mut process).unwrap(), 1);
    let end = process.finish();
    assert_eq!((end.failure, end.outputs), (None, Outputs::Safe));
}

/// The process gets its slots before the pulses run, and not only when the recorder
/// asks for an event.
#[test]
fn a_recorder_may_pause_after_a_start() {
    let bench = Bench::new();
    let script = Script {
        pace: Pace::RealTime,
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(script), long_limits());
    let mut process = supervisor.start().unwrap();
    let request = request(2);
    let opened = open(&mut process, &request).unwrap();
    let mut pool = pool(request.slot_layout(&opened.applied).unwrap(), 200);
    for pause in [250, 450] {
        process.hand_over(pool).unwrap();
        process.start_capture(START).unwrap();
        std::thread::sleep(Duration::from_millis(pause));
        for _ in 0..20 {
            group(&mut process).unwrap();
        }
        process.stop_capture(STOP).unwrap();
        let end = loop {
            match next(&mut process).unwrap() {
                Event::Group(_) | Event::Started(Ok(_)) => {}
                Event::Stopped(Ok(end)) => break end,
                other => panic!("unexpected {other:?}"),
            }
        };
        assert_eq!(end.lost, [(Camera1, Ok(0)), (Camera2, Ok(0))].into());
        process.request_pool().unwrap();
        pool = match next(&mut process).unwrap() {
            Event::PoolReturned(Ok(pool)) => pool,
            other => panic!("unexpected {other:?}"),
        };
    }
}

/// The pause may be as long as the slots last, and not only as long as one message has slots.
#[test]
fn all_slots_that_a_pause_needs_are_granted_with_the_start() {
    let bench = Bench::new();
    let script = Script {
        pace: Pace::RealTime,
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(script), long_limits());
    let mut process = supervisor.start().unwrap();
    capture(&mut process, &request(2), 2500, START).unwrap();
    assert_eq!(process.pool().unwrap().usage().granted, 2500);
    // More than 1000 pulses.
    std::thread::sleep(Duration::from_secs(6));
    for pulse in 1..=1100 {
        assert_group(&group(&mut process).unwrap(), pulse);
    }
    assert_eq!(process.finish().outputs, Outputs::Safe);
}

/// A slot that the recorder has freed since its last event counts as well.
#[test]
fn a_start_grants_the_slots_that_have_become_free() {
    let bench = Bench::new();
    let mut supervisor = bench.supervisor(simulated(bench.script()), long_limits());
    let mut process = supervisor.start().unwrap();
    capture(&mut process, &request(2), 2, START).unwrap();
    let held = [group(&mut process).unwrap(), group(&mut process).unwrap()];
    process.stop_capture(STOP).unwrap();
    while !matches!(next(&mut process).unwrap(), Event::Stopped(Ok(_))) {}
    drop(held);
    process.start_capture(START).unwrap();
    assert_eq!(process.pool().unwrap().usage().granted, 2);
}

/// A slot that becomes free after the request stays with the recorder.
#[test]
fn a_process_that_returns_its_slots_gets_no_other() {
    let bench = Bench::new();
    let mut supervisor = bench.supervisor(simulated(bench.script()), long_limits());
    let mut process = supervisor.start().unwrap();
    capture(&mut process, &request(2), 2, START).unwrap();
    let held = [group(&mut process).unwrap(), group(&mut process).unwrap()];
    process.stop_capture(STOP).unwrap();
    // The last message of the stop, so nothing else is on its way.
    let mut any = || process.next(Instant::now() + PATIENCE).unwrap().unwrap();
    while !matches!(any(), Event::LinkErrors(_)) {}
    stop(&process);
    process.request_pool().unwrap();
    drop(held);
    let nothing = process.next(Instant::now() + Duration::from_millis(20));
    assert!(matches!(nothing, Ok(None)), "{nothing:?}");
    assert_eq!(
        process.start_capture(START),
        Err(RequestError::NotAnsweredYet(Operation::ReturnPool))
    );
    assert_eq!(process.pool().unwrap().usage().granted, 0);
    signal(&process, Signal::CONT);
    let event = next(&mut process).unwrap();
    let Event::PoolReturned(Ok(pool)) = event else {
        panic!("unexpected {event:?}");
    };
    assert_eq!(pool.usage().free, 2);
}

/// Every message for a process that is busy can hold up the recorder, and a capture
/// without new slots loses images.
#[test]
fn a_start_that_cannot_go_well_is_refused_before_anything_is_sent() {
    let bench = Bench::new();
    let mut supervisor = bench.supervisor(simulated(bench.script()), long_limits());
    let mut process = supervisor.start().unwrap();
    // More slots than one message grants.
    capture(&mut process, &request(2), 2500, START).unwrap();
    let granted = |process: &CameraProcess<'_>| process.pool().unwrap().usage().granted;
    let before = granted(&process);
    let refused = |operation| Err(RequestError::NotAnsweredYet(operation));
    assert_eq!(process.start_capture(START), refused(Operation::Start));
    assert_eq!(granted(&process), before);
    started(&mut process).unwrap();

    // The process refuses this during a capture, but the answer is not there yet.
    process.request_pool().unwrap();
    process.stop_capture(STOP).unwrap();
    assert_eq!(process.start_capture(START), refused(Operation::ReturnPool));
    while !matches!(next(&mut process).unwrap(), Event::PoolReturned(Err(_))) {}
    // Of the capture that ends now, a fault can still arrive.
    assert_eq!(process.start_capture(START), refused(Operation::Stop));
    while !matches!(next(&mut process).unwrap(), Event::Stopped(Ok(_))) {}
    process.start_capture(START).unwrap();
    started(&mut process).unwrap();
    assert_eq!(process.finish().outputs, Outputs::Safe);
}

/// The images that wait for a slot belong to the recording as well.
#[test]
fn ending_during_a_stop_still_gets_all_groups() {
    let bench = Bench::new();
    let seventh = Step::TakeImage {
        camera: Camera1,
        pulse: 7,
    };
    // It does nothing, but the board notes this step then.
    let mark = PlannedFault::new(seventh, Fault::Slow(Duration::ZERO));
    let script = Script {
        faults: vec![mark],
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(script), long_limits());
    let mut process = supervisor.start().unwrap();
    capture(&mut process, &request(2), 6, START).unwrap();
    let held: Vec<_> = (0..6).map(|_| group(&mut process).unwrap()).collect();
    bench.wait_for_board("an image without a slot", |board| board.has_begun(seventh));
    process.stop_capture(STOP).unwrap();
    // It would get no more slots then.
    let refused = Err(RequestError::NotAnsweredYet(Operation::Stop));
    assert_eq!(process.request_pool(), refused);
    // Until then more images can come than there are slots.
    bench.wait_for_board("the end of the pulses", |board| !board.pulses_running);
    // The process has asked for a slot in vain by now.
    std::thread::sleep(Duration::from_millis(50));
    drop(held);
    let end = process.finish();
    assert_eq!((end.failure, end.outputs), (None, Outputs::Safe));
    let mut boundaries = None;
    for event in &end.events {
        if let Event::Stopped(stopped) = event {
            boundaries = Some(stopped.as_ref().unwrap().boundaries.clone());
        }
    }
    let boundaries = boundaries.unwrap();
    assert!(boundaries.settled(), "{boundaries:?}");
    let received = boundaries.later.cameras[&Camera1].received;
    assert!(received > 6);
    assert_eq!(groups(end.events).count() as u64, received - 6);
}

#[test]
fn a_flood_of_output_is_cut_and_holds_nothing_up() {
    let bench = Bench::new();
    let at = Step::TakeImage {
        camera: Camera1,
        pulse: 2,
    };
    let script = Script {
        faults: vec![PlannedFault::new(at, Fault::Print(20_000_000))],
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(script), long_limits());
    let mut process = supervisor.start().unwrap();
    capture(&mut process, &request(2), 4, START).unwrap();
    for pulse in 1..=5 {
        assert_group(&group(&mut process).unwrap(), pulse);
    }
    let output = process.finish().output;
    assert!((60_000..=65_536).contains(&output.text.len()));
    let all = output.dropped_bytes + output.text.len() as u64;
    assert_eq!(all, 40_000_000);
    assert!(output.text.ends_with("vvv\n"));
}

#[test]
fn a_program_that_is_no_camera_program_is_refused() {
    let bench = Bench::new();
    let file = bench.path("received");
    let start = |script: &str| {
        let limits = Limits {
            hello: Duration::from_millis(700),
            ..long_limits()
        };
        let mut supervisor = bench.supervisor(shell(script, &file), limits);
        let error = supervisor.start().unwrap_err();
        assert!(supervisor.settle().is_none(), "no camera was opened");
        error
    };
    let other = VERSION + 1;
    // It gets the version of the recorder and nothing after it.
    let error = start(&format!(
        r#"printf 'CRCAMERA\{other:03o}\000\000\000\001\000\000\000' >&0; exec cat > "$0""#
    ));
    assert_eq!(
        error.to_string(),
        format!(
            "cannot use the camera program: the other program speaks version {other} of the \
             camera protocol instead of {VERSION}, install recorder and camera program from \
             the same release"
        )
    );
    let received = fs::read(&file).unwrap_or_default();
    assert!(received.len() <= Hello::BYTES);

    let error = start("printf 'something that is no hello' >&0; sleep 1000");
    assert!(
        error
            .to_string()
            .ends_with("does not speak the camera protocol")
    );

    let error = start(r"printf 'no \033[31mlibrary\007\n' >&2; exit 5");
    assert_eq!(
        error.to_string(),
        "the camera program did not answer: the camera process ended with code 5"
    );
    let StartError::NoAnswer { output, .. } = error else {
        panic!("it answered")
    };
    assert_eq!(output.text, "no \u{fffd}[31mlibrary\u{fffd}\n");
    // What the system does if the SDK of the vendor is not installed.
    let error = start("echo 'libsynthetic.so: cannot open' >&2; exit 127");
    let advice = "a library is missing: install the version of the Framegrabber SDK";
    assert!(error.to_string().contains(advice));
    assert!(!error.to_string().contains("libsynthetic.so"));
    let StartError::NoAnswer { output, .. } = error else {
        panic!("it answered")
    };
    assert_eq!(output.text, "libsynthetic.so: cannot open\n");

    let error = start("printf CRCAM >&0; sleep 1000");
    assert!(matches!(
        error,
        StartError::NoAnswer {
            exit: Exit::Signal(9),
            ..
        }
    ));

    let mut missing = bench.supervisor(simulated(Script::default()), long_limits());
    assert!(missing.start().is_ok());
    drop(missing);
    let program = CameraProgram {
        path: bench.path("missing"),
        ..Default::default()
    };
    let mut missing = bench.supervisor(program, long_limits());
    assert!(matches!(missing.start(), Err(StartError::Program(_))));
}

#[test]
fn the_process_gets_nothing_of_the_recorder_but_its_socket_and_the_device_file() {
    let bench = Bench::new();
    let secret = fs::File::create(bench.path("secret")).unwrap();
    // This one stays open in every child that does not close it.
    let inherited = rustix::io::dup(&secret).unwrap();
    assert!(fs::exists(format!("/proc/self/fd/{}", inherited.as_raw_fd())).unwrap());
    let script = "ls -lv /proc/$$/fd; cat /proc/$$/stat; echo $$ $SYNTHETIC; exit 1";
    let file = bench.path("unused");
    let mut supervisor = bench.supervisor(shell(script, &file), long_limits());
    let Err(StartError::NoAnswer { output, .. }) = supervisor.start() else {
        panic!("it answered");
    };
    let text = output.text;
    assert!(!text.contains("secret"), "{text}");
    let open: Vec<_> = text.lines().filter(|line| line.contains(" -> ")).collect();
    let [socket, output, errors, device] = open[..] else {
        panic!("{text}");
    };
    assert!(socket.contains("socket:") && output.contains("pipe:") && errors.contains("pipe:"));
    assert!(device.ends_with("/device"), "{text}");
    let id = text.lines().last().unwrap();
    let id = id.strip_suffix(" for the program").unwrap();
    // Its own process group and session, and no terminal.
    assert!(text.contains(&format!(" {id} {id} 0 -1 ")), "{text}");
}

/// A program started by the vendor's library must not outlive the cameras, and it
/// must not keep the supervisor waiting by holding the pipe and the socket open.
#[test]
fn what_the_process_started_ends_with_it() {
    let bench = Bench::new();
    let file = bench.path("child");
    let limits = Limits {
        hello: Duration::from_millis(700),
        ..long_limits()
    };
    let script = r#"sleep 1000 <&0 & echo $! > "$0"; exit 1"#;
    let mut supervisor = bench.supervisor(shell(script, &file), limits);
    let error = supervisor.start().unwrap_err();
    assert!(matches!(error, StartError::NoAnswer { .. }));
    let child = fs::read_to_string(&file).unwrap();
    eventually("the end of its child", || {
        has_ended(child.trim()).then_some(())
    });
}

#[test]
fn the_device_file_is_open_from_before_the_start_until_after_the_cleanup() {
    let bench = Bench::new();
    let device = bench.path("device");
    let missing = Supervisor::new(simulated(bench.script()), &device, long_limits());
    let error = missing.unwrap_err();
    assert!(error.to_string().starts_with(&format!(
        "cannot open the frame grabber {}",
        device.display()
    )));

    let is_open = || {
        let open = fs::read_dir("/proc/self/fd").unwrap();
        open.filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
            .any(|path| path == device)
    };
    let slow_clean_up = Script {
        faults: vec![PlannedFault::new(
            Step::CleanUp,
            Fault::Slow(Duration::from_millis(200)),
        )],
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(slow_clean_up), long_limits());
    assert!(is_open());
    let mut process = supervisor.start().unwrap();
    capture(&mut process, &request(2), 4, START).unwrap();
    group(&mut process).unwrap();
    drop(process);
    assert!(is_open());
    // Waits for the cleanup.
    drop(supervisor);
    assert!(!is_open());
    let board = bench.board();
    assert!(!board.pulses_running);
    assert!(board.has_begun(Step::CleanUp));
}

/// Opening the board would stop the pulses of the recording.
#[test]
fn nobody_else_gets_the_board_during_a_recording() {
    let bench = Bench::new();
    let script = Script {
        board_is_shared: true,
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(script.clone()), long_limits());
    let mut process = supervisor.start().unwrap();
    capture(&mut process, &request(2), 4, START).unwrap();
    group(&mut process).unwrap();
    let device = bench.path("device");
    let second = Supervisor::new(simulated(script), &device, long_limits());
    let error = second.unwrap_err();
    assert!(error.is_in_use());
    let text = error.to_string();
    assert!(text.contains("in use by another recording"), "{text}");
    assert!(bench.board().pulses_running);
    group(&mut process).unwrap();
    assert_eq!(process.finish().outputs, Outputs::Safe);
}

/// It has the lock of the device file, but none of the programs that it starts may keep it.
#[test]
fn a_camera_process_has_the_device_file_for_itself() {
    let bench = Bench::new();
    let mut supervisor = bench.supervisor(simulated(bench.script()), long_limits());
    let mut process = supervisor.start().unwrap();
    open(&mut process, &request(2)).unwrap();
    const CLOSED_BY_EXEC: i32 = OFlags::CLOEXEC.bits() as i32;
    let directory = format!("/proc/{}", process.id());
    let files = fs::read_dir(format!("{directory}/fd")).unwrap();
    let flags = files.filter_map(|file| {
        let file = file.unwrap();
        let is_device = fs::read_link(file.path()).ok()? == bench.path("device");
        let number = file.file_name().into_string().unwrap();
        let info = fs::read_to_string(format!("{directory}/fdinfo/{number}")).ok()?;
        let flags = info.lines().find_map(|line| line.strip_prefix("flags:"));
        let flags = i32::from_str_radix(flags.unwrap().trim(), 8).unwrap();
        is_device.then_some(flags & CLOSED_BY_EXEC)
    });
    assert_eq!(flags.collect::<Vec<_>>(), [CLOSED_BY_EXEC]);
}

#[test]
fn a_cleanup_that_hangs_is_killed_and_the_next_start_still_works() {
    let bench = Bench::new();
    let script = Script {
        faults: vec![PlannedFault::new(Step::CleanUp, Fault::Hang)],
        ..bench.script()
    };
    let limits = Limits {
        clean_up: Duration::from_millis(700),
        ..long_limits()
    };
    let mut supervisor = bench.supervisor(simulated(script), limits);
    let mut process = supervisor.start().unwrap();
    open(&mut process, &request(2)).unwrap();
    signal(&process, Signal::KILL);
    let end = process.finish();
    assert_eq!(end.outputs, Outputs::Unknown);
    let clean_up = supervisor.settle().unwrap();
    assert_eq!(
        clean_up.report,
        Err("the cleanup of the cameras did not end in time".to_owned())
    );
    let mut process = supervisor.start().unwrap();
    open(&mut process, &request(2)).unwrap();
    assert_eq!(process.finish().outputs, Outputs::Safe);
}

/// A process in a hanging driver call survives SIGKILL. No test can cause that, but
/// a supervisor that does not wait at all sees the same.
#[test]
fn a_process_that_survives_its_kill_keeps_its_slots_and_the_board() {
    let bench = Bench::new();
    let limits = Limits {
        kill: Duration::ZERO,
        ..short_limits()
    };
    let script = Script {
        faults: vec![PlannedFault::new(Step::Close, Fault::Hang)],
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(script), limits);
    let mut process = supervisor.start().unwrap();
    capture(&mut process, &request(2), 4, START).unwrap();
    let kept = group(&mut process).unwrap();
    let end = process.finish();
    assert_eq!(end.outputs, Outputs::Unknown);
    assert_group(&kept, 1);
    // Very rarely it ends within the time between two calls.
    assert_eq!(end.pool.is_none(), end.exit == Exit::StillRunning);

    eventually("the next start", || match supervisor.start() {
        Ok(process) => {
            drop(process);
            Some(())
        }
        Err(StartError::PreviousStillRuns { .. }) => None,
        Err(error) => panic!("{error}"),
    });
    assert_cleaned_up(&bench, &mut supervisor);
}

/// An earlier cleanup says nothing about the outputs that a later process left on.
#[test]
fn a_process_that_survives_its_kill_is_cleaned_up_once_it_has_ended() {
    for dropped in [false, true] {
        let bench = Bench::new();
        let limits = Limits {
            kill: Duration::ZERO,
            ..short_limits()
        };
        let mut supervisor = bench.supervisor(simulated(bench.script()), limits);
        let mut process = supervisor.start().unwrap();
        open(&mut process, &request(2)).unwrap();
        signal(&process, Signal::KILL);
        assert_eq!(process.finish().outputs, Outputs::Unknown);
        assert_cleaned_up(&bench, &mut supervisor);

        let mut process = supervisor.start().unwrap();
        capture(&mut process, &request(2), 4, START).unwrap();
        group(&mut process).unwrap();
        let id = process.id().to_string();
        // This kills it and does not wait at all.
        drop(process);
        let clean_ups = || {
            let log = bench.board().log;
            log.iter().filter(|line| line.contains("CleanUp")).count()
        };
        if dropped {
            eventually("the end of the process", || has_ended(&id).then_some(()));
            drop(supervisor);
        } else {
            eventually("a cleanup", || {
                let safe = supervisor.settle().unwrap().outputs_are_safe();
                // Never the result of the earlier one.
                assert!(!safe || clean_ups() == 2);
                safe.then_some(())
            });
        }
        assert_eq!(clean_ups(), 2);
        assert!(bench.board().is_safe());
    }
}

#[test]
fn the_result_of_a_cleanup_is_not_that_of_the_next_process() {
    let bench = Bench::new();
    let mut supervisor = bench.supervisor(simulated(bench.script()), long_limits());
    let mut process = supervisor.start().unwrap();
    open(&mut process, &request(2)).unwrap();
    drop(process);
    assert_cleaned_up(&bench, &mut supervisor);
    let mut process = supervisor.start().unwrap();
    open(&mut process, &request(2)).unwrap();
    assert_eq!(process.finish().outputs, Outputs::Safe);
    assert_eq!(supervisor.settle(), None);
}

/// The pulses run until somebody else has the board.
#[test]
fn a_failed_cleanup_stays_known_until_a_process_has_used_the_board() {
    let bench = Bench::new();
    let script = Script {
        faults: vec![PlannedFault::new(Step::CleanUp, Fault::Crash)],
        ..bench.script()
    };
    let path = bench.path("program");
    std::os::unix::fs::symlink(PROGRAM, &path).unwrap();
    let program = CameraProgram {
        path: path.clone(),
        ..simulated(script)
    };
    let mut supervisor = bench.supervisor(program, long_limits());
    let mut process = supervisor.start().unwrap();
    capture(&mut process, &request(2), 4, START).unwrap();
    group(&mut process).unwrap();
    signal(&process, Signal::KILL);
    process.finish();
    let failed = supervisor.settle().unwrap().clone();
    assert!(!failed.outputs_are_safe() && bench.board().pulses_running);

    let unused = supervisor.start().unwrap().finish();
    assert_eq!(unused.outputs, Outputs::Untouched);
    assert_eq!(supervisor.settle(), Some(&failed));
    std::fs::remove_file(&path).unwrap();
    supervisor.start().unwrap_err();
    assert_eq!(supervisor.settle(), Some(&failed));

    std::os::unix::fs::symlink(PROGRAM, &path).unwrap();
    let mut process = supervisor.start().unwrap();
    open(&mut process, &request(2)).unwrap();
    assert_eq!(process.finish().outputs, Outputs::Safe);
    assert_eq!(supervisor.settle(), None);
}

/// Neither the cleanup nor the process before it may still have the board.
#[test]
fn no_process_starts_beside_a_cleanup_that_survived_its_kill() {
    let bench = Bench::new();
    let script = Script {
        faults: vec![PlannedFault::new(Step::CleanUp, Fault::Hang)],
        ..bench.script()
    };
    let limits = Limits {
        kill: Duration::ZERO,
        clean_up: Duration::from_millis(50),
        ..long_limits()
    };
    let mut supervisor = bench.supervisor(simulated(script), limits);
    // The killed cleanup mostly still lives when the next start looks.
    eventually("a refused start", || {
        match supervisor.start() {
            Ok(mut process) => open(&mut process, &request(2)).map(drop).unwrap_or(()),
            Err(StartError::PreviousStillRuns { .. }) => return Some(()),
            Err(error) => panic!("{error}"),
        }
        None
    });
}

#[test]
fn the_next_process_starts_after_the_cleanup() {
    let bench = Bench::new();
    let slow = Fault::Slow(Duration::from_millis(500));
    let script = Script {
        faults: vec![PlannedFault::new(Step::CleanUp, slow)],
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(script), long_limits());
    let mut process = supervisor.start().unwrap();
    capture(&mut process, &request(2), 4, START).unwrap();
    group(&mut process).unwrap();
    drop(process);
    assert!(bench.board().pulses_running);
    let process = supervisor.start().unwrap();
    assert!(bench.board().is_safe());
    drop(process);
}

#[test]
fn the_device_file_stays_open_while_the_board_may_still_write() {
    let bench = Bench::new();
    let script = Script {
        faults: vec![PlannedFault::new(Step::CleanUp, Fault::Crash)],
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(script), long_limits());
    let mut process = supervisor.start().unwrap();
    open(&mut process, &request(2)).unwrap();
    let killed = Instant::now();
    drop(process);
    drop(supervisor);
    assert!(killed.elapsed() >= Duration::from_secs(1));
}

#[test]
fn image_slots_are_asked_back_only_from_a_process_that_has_them() {
    let bench = Bench::new();
    let mut supervisor = bench.supervisor(simulated(bench.script()), long_limits());
    let mut process = supervisor.start().unwrap();
    assert_eq!(process.request_pool(), Err(RequestError::NoPool));
    assert_eq!(process.start_capture(START), Err(RequestError::NoPool));
    capture(&mut process, &request(2), 4, START).unwrap();
    group(&mut process).unwrap();
    // It fills them at the moment.
    process.request_pool().unwrap();
    loop {
        match next(&mut process).unwrap() {
            Event::Group(_) | Event::Started(Ok(_)) => {}
            Event::PoolReturned(Err(CameraError::NotPossibleNow(_))) => break,
            other => panic!("unexpected {other:?}"),
        }
    }
    // More than it had when it was asked.
    for _ in 0..8 {
        group(&mut process).unwrap();
    }
    process.stop_capture(STOP).unwrap();
    while !matches!(next(&mut process).unwrap(), Event::Stopped(Ok(_))) {}
    process.request_pool().unwrap();
    assert!(process.pool().is_some(), "it still has them");
    let event = next(&mut process).unwrap();
    assert!(matches!(event, Event::PoolReturned(Ok(_))), "{event:?}");
    assert_eq!(process.request_pool(), Err(RequestError::NoPool));
}

/// What a camera process can send, with wrong answers and damaged messages.
fn messages() -> impl Strategy<Value = Vec<u8>> {
    let failed = || CameraError::Failed("synthetic".to_owned());
    let report = ReleaseReport {
        triggers_stopped: Ok(()),
        acknowledgement_low: Err(failed()),
        released: Ok(()),
    };
    let time = MonotonicNanos(77);
    let switch_failure = move || SwitchError {
        error: failed(),
        timing: Some(Switched {
            started: time,
            completed: time,
        }),
    };
    let valid = (0..11_u8).prop_map(move |kind| {
        let message = match kind {
            0 => FromCameras::PoolTaken { handover: 1 },
            1 => FromCameras::Opened(Err(failed().into())),
            2 => FromCameras::PoolReturned {
                handover: Some(1),
                result: Ok(()),
            },
            3 => FromCameras::AcknowledgementRaised(Err(switch_failure())),
            4 => FromCameras::AcknowledgementLowered(Err(switch_failure())),
            5 => FromCameras::Closed(Some(report.clone())),
            6 => FromCameras::Counters(
                1,
                CounterReport {
                    at: time,
                    cameras: [].into(),
                },
            ),
            7 => FromCameras::InputPaused {
                capture: 1,
                from: time,
                to: time,
            },
            8 => FromCameras::Fault(1, failed().into()),
            9 => FromCameras::SlotWait(1),
            _ => FromCameras::CleanedUp(report.clone()),
        };
        encode(message).unwrap()
    });
    let damaged = (valid.clone(), any::<prop::sample::Index>(), any::<u8>()).prop_map(
        |(mut bytes, at, value)| {
            let at = at.index(bytes.len());
            bytes[at] = value;
            bytes
        },
    );
    let cut = (valid.clone(), any::<prop::sample::Index>()).prop_map(|(mut bytes, at)| {
        bytes.truncate(at.index(bytes.len()));
        bytes
    });
    let random = prop::collection::vec(any::<u8>(), 1..200);
    let part = prop_oneof![5 => valid, 2 => damaged, 1 => cut, 1 => random];
    prop::collection::vec(part, 0..8).prop_map(|parts| parts.concat())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 60,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn any_bytes_from_the_process_end_in_a_failure_that_leaves_the_pool(bytes in messages()) {
        let bench = Bench::new();
        let file = bench.path("messages");
        let hello = Hello { version: VERSION, process_id: 1 }.into_bytes();
        fs::write(&file, [&hello[..], &bytes].concat()).unwrap();
        let script = r#"cat "$0" >&0"#;
        let mut supervisor = bench.supervisor(shell(script, &file), long_limits());
        let mut process = supervisor.start().unwrap();
        let request = request(2);
        let applied = cam_recorder_config::Readback {
            frame_rate_hz: 200.0,
            pulse_width_us: 20.0,
            cameras: request.cameras.values().map(|camera| {
                let readback = cam_recorder_config::CameraReadback {
                    pixel_format: request.pixel_format,
                    settings: camera.settings.clone(),
                };
                (camera.hardware_id.clone(), readback)
            }).collect(),
        };
        process.hand_over(pool(request.slot_layout(&applied).unwrap(), 3)).unwrap();
        let mut returned = None;
        let failure = loop {
            match process.next(Instant::now() + support::PATIENCE) {
                Ok(Some(Event::PoolReturned(Ok(pool)))) => returned = Some(pool),
                Ok(event) => prop_assert!(event.is_some()),
                Err(failure) => break failure,
            }
        };
        prop_assert!(matches!(failure, Failure::Ended | Failure::WrongMessage(_)), "{failure}");
        let end = process.finish();
        for event in end.events {
            if let Event::PoolReturned(Ok(pool)) = event {
                returned = Some(pool);
            }
        }
        let pool = returned.or(end.pool).unwrap();
        prop_assert_eq!(pool.usage().free, 3);
    }
}

/// Prints how long groups are under way. Run it alone and with `--release`.
#[test]
#[ignore = "a measurement"]
fn measure_the_time_from_a_finished_group_to_its_arrival() {
    let bench = Bench::new();
    let script = Script {
        pace: Pace::RealTime,
        // The answers are slow, which must not matter to the groups.
        faults: vec![PlannedFault::new(
            Step::RaiseAcknowledgement,
            Fault::Slow(Duration::from_millis(50)),
        )],
        ..bench.script()
    };
    let mut supervisor = bench.supervisor(simulated(script), long_limits());
    let mut process = supervisor.start().unwrap();
    let mut request = request(4);
    for camera in request.cameras.values_mut() {
        camera.settings.readout_region =
            cam_recorder_model::ReadoutRegion::new(0, 0, 2048, 1536).unwrap();
        camera.settings.exposure_time_us = 500.0;
    }
    let start = StartCapture {
        watch_front_input: true,
        ..START
    };
    capture(&mut process, &request, 16, start).unwrap();
    let (mut arrival, mut transfer, mut lost) = (Vec::new(), Vec::new(), 0);
    while arrival.len() < 6000 {
        if let Event::Group(group) = next(&mut process).unwrap() {
            if arrival.len() % 100 == 50 {
                process.pulse_acknowledgement(QUIET).unwrap();
            }
            arrival.push(group.arrived.since(group.finished));
            for frame in group.frames.values() {
                let cam_recorder_camera_protocol::Frame::Delivered(facts) = frame else {
                    panic!("a frame is missing");
                };
                lost = lost.max(facts.lost);
                transfer.push(group.arrived.since(MonotonicNanos(facts.transferred_ns)));
            }
        }
    }
    for (what, times) in [("finished", &mut arrival), ("transferred", &mut transfer)] {
        times.sort();
        let (median, last) = (times[times.len() / 2], times[times.len() - 1]);
        let most = times[times.len() * 999 / 1000];
        println!("{what} to arrived: median {median:?}, 99.9 % {most:?}, maximum {last:?}");
    }
    // Copying takes most of the frame period, so other programs can cause this.
    println!("images lost by one camera: {lost}");
}
