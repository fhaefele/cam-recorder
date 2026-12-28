//! The pulses and the acknowledgement after calls that fail.

use std::{
    thread,
    time::{Duration, Instant},
};

use cam_recorder_camera_process::{ENDING_LIMIT, SWITCH_OFF_LIMIT};
use cam_recorder_camera_protocol::{
    CameraError, ExitReason, FromCameras, QuietBoundaries, ReleaseReport, StartCapture,
    StopCapture, SwitchError, ToCameras,
};
use cam_recorder_camera_simulation::{Board, Fault, Incident, Pace, PlannedFault, Script, Step};
use cam_recorder_images::ImagePool;
use cam_recorder_model::CameraName::{self, Camera1, Camera2};

use crate::{
    recorder::{Recorder, accept},
    support::{Bench, START, STOP, request},
};

const FOREVER: Duration = Duration::from_secs(1000);

fn fail(step: Step, text: &str) -> PlannedFault {
    PlannedFault::new(step, Fault::Fail(text.to_owned()))
}

fn with_faults(bench: &Bench, faults: impl Into<Vec<PlannedFault>>) -> Recorder {
    Recorder::start(Script {
        faults: faults.into(),
        ..bench.script()
    })
}

fn start_error(recorder: &mut Recorder) -> String {
    loop {
        match recorder.next() {
            FromCameras::Started(_, Err(error)) => return error.to_string(),
            FromCameras::Group(..) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// The report in the last message.
fn closed(messages: &[FromCameras]) -> &ReleaseReport {
    match messages.last() {
        Some(FromCameras::Closed(Some(report))) => report,
        other => panic!("unexpected {other:?}"),
    }
}

fn close(mut recorder: Recorder) {
    recorder.send(ToCameras::Close);
    let messages = recorder.until_end();
    let report = closed(&messages);
    assert!(report.outputs_are_safe() && report.released.is_ok());
    assert_eq!(recorder.reason(), Some(ExitReason::Finished));
}

#[test]
fn a_capture_that_fails_before_the_pulses_is_an_error_of_the_start() {
    let bench = Bench::new();
    let step = Step::WaitImage {
        camera: Camera1,
        taken: 0,
    };
    let mut recorder = with_faults(&bench, [fail(step, "no buffer")]);
    let _pool = recorder.default_capture(&request(2));
    // This is the first message, so there was no fault before it.
    assert_eq!(start_error(&mut recorder), "no buffer");
    close(recorder);
    assert!(!bench.board().log.contains(&"pulses on".to_owned()));
}

#[test]
fn images_before_the_pulses_are_an_error_of_the_start() {
    let not_quiet = "images or pulses arrive although the generator is stopped";
    let missing = "camera1 delivered no image within 40 ms after the others";
    let start = StartCapture {
        group_limit: Duration::from_millis(40),
        ..START
    };
    let stray = |camera| Incident::StrayImage {
        camera,
        after: Duration::ZERO,
    };
    let later = |camera| Incident::StrayImage {
        camera,
        after: Duration::from_millis(100),
    };
    let step = Step::ReadLinkErrors { camera: Camera1 };
    let slow = PlannedFault::new(step, Fault::Slow(Duration::from_millis(250)));
    // The third one belongs to the first reading of all counts, and the fourth to the last.
    let slow_count = PlannedFault::new(
        Step::ReadPulseCount,
        Fault::Slow(Duration::from_millis(250)),
    );
    let slow_count = slow_count.after(3).times(1);
    for (incidents, faults, expected) in [
        (vec![stray(Camera2)], vec![], missing),
        // Together they look like the first group.
        (vec![stray(Camera1), stray(Camera2)], vec![], not_quiet),
        (vec![Incident::ForeignPulses], vec![], not_quiet),
        // While the counters of the connections are read.
        (vec![later(Camera1), later(Camera2)], vec![slow], not_quiet),
        // While the pulses are counted for the last time.
        (
            vec![later(Camera1), later(Camera2)],
            vec![slow_count],
            not_quiet,
        ),
    ] {
        let bench = Bench::new();
        let mut recorder = Recorder::start(Script {
            incidents,
            faults,
            ..bench.script()
        });
        let pool = recorder.capture(&request(2), 4, start);
        let error = loop {
            match recorder.next() {
                FromCameras::Started(_, Err(error)) => break error.to_string(),
                FromCameras::Group(_, group) => {
                    drop(pool.accept(group.slot).unwrap());
                    recorder.grant(&pool);
                }
                other => panic!("unexpected {other:?}"),
            }
        };
        assert_eq!(error, expected);
        close(recorder);
        assert!(!bench.board().log.contains(&"pulses on".to_owned()));
    }
}

/// Between two readings of the counts it leaves the driver, and it is in none of them until the
/// call that takes it has returned.
#[test]
fn an_image_before_the_pulses_that_is_being_taken_is_an_error_of_the_start() {
    let bench = Bench::new();
    let (camera, pulse) = (Camera1, 0);
    let mut recorder = Recorder::start(Script {
        incidents: vec![Incident::StrayImage {
            camera,
            after: Duration::from_millis(100),
        }],
        faults: vec![PlannedFault::new(
            Step::TakeImage { camera, pulse },
            Fault::Slow(Duration::from_millis(250)),
        )],
        ..bench.script()
    });
    let start = StartCapture {
        group_limit: Duration::from_millis(40),
        quiet: Duration::from_millis(200),
        ..START
    };
    let _pool = recorder.capture(&request(2), 4, start);
    assert_eq!(
        start_error(&mut recorder),
        "camera2 delivered no image within 40 ms after the others"
    );
    close(recorder);
    assert!(!bench.board().log.contains(&"pulses on".to_owned()));
}

/// On a busy computer the thread that takes the images can be held up. The call begins while the
/// pulses are counted for the last time, and returns after that.
#[test]
fn a_call_that_returns_late_refuses_a_start_only_with_an_image() {
    let ms = Duration::from_millis;
    let camera = Camera1;
    // The fourth reading ends the pair of quiet readings.
    let slow_count = PlannedFault::new(Step::ReadPulseCount, Fault::Slow(ms(500)));
    let slow_count = slow_count.after(3).times(1);
    // Each of these calls takes 5 ms.
    let wait = |calls_before, time| {
        let step = Step::WaitImage { camera, taken: 0 };
        let slow = PlannedFault::new(step, Fault::Slow(time));
        slow.after(calls_before).times(1)
    };
    let take = Step::TakeImage { camera, pulse: 0 };
    let take = PlannedFault::new(take, Fault::Slow(ms(700)));
    let stray = Incident::StrayImage {
        camera,
        after: ms(350),
    };
    let arrives = "images or pulses arrive although the generator is stopped";
    let unknown = "it is not known whether images still arrive before the pulses, because a call \
                   to the cameras did not return in time";
    for (incidents, late, expected) in [
        (vec![], wait(60, ms(700)), None),
        (vec![stray], take, Some(CameraError::failed(arrives))),
        (
            vec![],
            wait(60, ms(2500)),
            Some(CameraError::failed(unknown)),
        ),
        // Already the first readings do not become complete.
        (
            vec![],
            wait(0, ms(2500)),
            Some(CameraError::UnsettledBaseline),
        ),
    ] {
        let bench = Bench::new();
        let mut recorder = Recorder::start(Script {
            incidents,
            faults: vec![slow_count.clone(), late],
            ..bench.script()
        });
        let _pool = recorder.default_capture(&request(2));
        let error = loop {
            match recorder.next() {
                FromCameras::Started(_, started) => break started.err(),
                FromCameras::Group(..) => {}
                other => panic!("unexpected {other:?}"),
            }
        };
        assert_eq!(error, expected);
        let has_pulses = bench.board().log.contains(&"pulses on".to_owned());
        assert_eq!(has_pulses, expected.is_none());
        close(recorder);
    }
}

/// The calls for the first camera say nothing about an image of the second one. It comes while
/// the last look before the pulses waits for such a call.
#[test]
fn an_image_that_comes_during_a_late_call_for_another_camera_refuses_the_start() {
    other_camera_arrives_during_wait(Duration::from_millis(890));
}

/// The first camera's next call is still running after the queues were
/// checked a second time. An empty answer says nothing about camera 2.
#[test]
fn an_image_queued_during_the_second_wait_refuses_the_start() {
    other_camera_arrives_during_wait(Duration::from_millis(1100));
}

#[test]
fn a_receiver_that_fails_during_the_last_question_prevents_pulses() {
    let ms = Duration::from_millis;
    let wait = Step::WaitImage {
        camera: Camera1,
        taken: 0,
    };
    let first = Step::ReadWaitingImages { camera: Camera1 };
    let second = Step::ReadWaitingImages { camera: Camera2 };
    let bench = Bench::new();
    // Hold the fourth question to camera 1 open. By now the baseline has
    // asked camera 2 three times and the receiver four times. Its fifth
    // attempt fails before the baseline can see another empty queue.
    let mut recorder = with_faults(
        &bench,
        [
            PlannedFault::new(wait, Fault::Slow(ms(250))),
            PlannedFault::new(first, Fault::Slow(ms(400)))
                .after_effect()
                .after(3)
                .times(1),
            fail(second, "camera 2 queue unreadable").after(7).times(1),
        ],
    );
    let start = StartCapture {
        quiet: ms(300),
        ..START
    };
    let _pool = recorder.capture(&request(2), 4, start);
    assert_eq!(start_error(&mut recorder), "camera 2 queue unreadable");
    close(recorder);
    assert!(!bench.board().has_begun(Step::StartTriggers));
}

fn other_camera_arrives_during_wait(after: Duration) {
    let ms = Duration::from_millis;
    let step = Step::WaitImage {
        camera: Camera1,
        taken: 0,
    };
    // Let the fifth wait begin before the receiver is asked to pause.
    let queue = Step::ReadWaitingImages { camera: Camera1 };
    let fourth = PlannedFault::new(queue, Fault::Slow(ms(60)))
        .after_effect()
        .after(3)
        .times(1);
    let bench = Bench::new();
    let mut recorder = Recorder::start(Script {
        // After the quiet readings, the fourth wait ends at about 1000 ms
        // and the fifth at 1250 ms. On a busy computer the image may arrive earlier.
        incidents: vec![Incident::StrayImage {
            camera: Camera2,
            after,
        }],
        faults: vec![PlannedFault::new(step, Fault::Slow(ms(250))), fourth],
        ..bench.script()
    });
    let start = StartCapture {
        quiet: ms(300),
        ..START
    };
    let _pool = recorder.capture(&request(2), 4, start);
    assert_eq!(
        start_error(&mut recorder),
        "images or pulses arrive although the generator is stopped"
    );
    close(recorder);
    assert!(!bench.board().log.contains(&"pulses on".to_owned()));
}

/// The driver has said already that nothing waits for the first camera. Its image comes and is
/// taken before the driver has answered for all cameras.
#[test]
fn an_image_that_is_taken_during_the_last_question_refuses_the_start() {
    stray_during_last_question(3, Vec::new());
}

/// The driver has removed the image from its queue, but the call that took it
/// has not returned when the last queue reading finishes.
#[test]
fn an_image_still_being_taken_after_the_last_question_refuses_the_start() {
    let take = Step::TakeImage {
        camera: Camera1,
        pulse: 0,
    };
    stray_during_last_question(
        3,
        vec![PlannedFault::new(
            take,
            Fault::Slow(Duration::from_millis(500)),
        )],
    );
}

/// Camera 1 reports an empty queue, but a stray image arrives before the
/// answer reaches the caller. The paused receiver cannot take it.
#[test]
fn a_stale_queue_reading_while_the_receiver_is_paused_cannot_start_pulses() {
    stray_during_last_question(4, Vec::new());
}

/// At 2 Hz the first foreign pulse arrives at 1 s, after the quiet readings.
/// The slow survey returns around 1.22 s. Until 1.35 s only the pulse
/// counter can show that the queued image count of zero is misleading.
#[test]
fn a_foreign_pulse_during_the_final_survey_refuses_start_before_its_image_arrives() {
    let ms = Duration::from_millis;
    let mut request = request(1);
    request.hardware.frame_rate_hz = 2.0;
    let start = StartCapture {
        quiet: ms(550),
        group_limit: ms(1100),
        ..START
    };
    let queue = Step::ReadWaitingImages { camera: Camera1 };
    for (step, before) in [(queue, 4), (Step::ReadPulseCount, 3)] {
        let bench = Bench::new();
        let stale = PlannedFault::new(step, Fault::Slow(ms(650)))
            .after_effect()
            .after(before)
            .times(1);
        let mut recorder = Recorder::start(Script {
            pace: Pace::RealTime,
            incidents: vec![
                Incident::DelayedForeignPulses { by: ms(500) },
                Incident::LateImage {
                    camera: Camera1,
                    pulse: 1,
                    by: ms(350),
                },
            ],
            faults: vec![stale],
            ..bench.script()
        });
        let _pool = recorder.capture(&request, 4, start);
        assert_eq!(
            start_error(&mut recorder),
            "images or pulses arrive although the generator is stopped"
        );
        close(recorder);
        assert!(!bench.board().has_begun(Step::StartTriggers));
    }
}

#[test]
fn a_permanently_slow_pulse_counter_cannot_keep_start_waiting_or_allow_pulses() {
    let bench = Bench::new();
    let step = Step::ReadPulseCount;
    let slow = PlannedFault::new(step, Fault::Slow(Duration::from_millis(25)));
    let mut recorder = with_faults(&bench, [slow]);
    let began = Instant::now();
    let _pool = recorder.default_capture(&request(1));
    let error = start_error(&mut recorder);
    assert!(error.contains("did not return in time"), "{error}");
    assert!(began.elapsed() < Duration::from_secs(5));
    close(recorder);
    assert!(!bench.board().has_begun(Step::StartTriggers));
}

fn stray_during_last_question(before: u32, mut faults: Vec<PlannedFault>) {
    let ms = Duration::from_millis;
    // Two readings of the counts come before, until 300 ms. The last look
    // asks twice with the reader running, then once with it paused.
    let step = Step::ReadWaitingImages { camera: Camera1 };
    let slow = PlannedFault::new(step, Fault::Slow(ms(500))).after_effect();
    faults.push(slow.after(before).times(1));
    let bench = Bench::new();
    let mut recorder = Recorder::start(Script {
        incidents: vec![Incident::StrayImage {
            camera: Camera1,
            after: ms(600),
        }],
        faults,
        ..bench.script()
    });
    let start = StartCapture {
        quiet: ms(300),
        group_limit: ms(5000),
        ..START
    };
    let _pool = recorder.capture(&request(2), 4, start);
    assert_eq!(
        start_error(&mut recorder),
        "images or pulses arrive although the generator is stopped"
    );
    close(recorder);
    assert!(!bench.board().has_begun(Step::StartTriggers));
}

#[test]
fn the_final_queue_check_can_retry_only_until_the_start_deadline() {
    let step = Step::ReadWaitingImages { camera: Camera1 };
    let stale = PlannedFault::new(step, Fault::Slow(Duration::from_millis(25)))
        .after_effect()
        .after(4);
    for recovers in [true, false] {
        let bench = Bench::new();
        let fault = if recovers {
            stale.clone().times(1)
        } else {
            stale.clone()
        };
        let mut recorder = with_faults(&bench, [fault]);
        let _pool = recorder.default_capture(&request(2));
        if recovers {
            recorder.wait_until_started();
        } else {
            let error = start_error(&mut recorder);
            assert!(error.contains("did not return in time"), "{error}");
        }
        assert!(bench.board().calls(step) >= 6);
        close(recorder);
        assert_eq!(bench.board().has_begun(Step::StartTriggers), recovers);
    }
}

/// The board was opened, so what an earlier process left on is off.
#[test]
fn a_missing_camera_does_not_leave_the_outputs_on() {
    let bench = Bench::new();
    bench.leave_outputs_on();
    let mut recorder = Recorder::start(Script {
        absent: vec!["synthetic-2".to_owned()],
        ..bench.script()
    });
    recorder.send(ToCameras::Open(request(2)));
    let missing = vec!["synthetic-2".to_owned()];
    assert_eq!(
        recorder.next(),
        FromCameras::Opened(Err(CameraError::CamerasMissing { missing }.into()))
    );
    close(recorder);
    assert!(bench.board().is_safe());
}

#[test]
fn pulses_that_run_after_a_failed_start_are_stopped() {
    let bench = Bench::new();
    let started = fail(Step::StartTriggers, "no readback");
    let mut recorder = with_faults(
        &bench,
        [
            started.after_effect().times(1),
            fail(Step::StopTriggers, "busy").times(2),
        ],
    );
    let before_start = Instant::now();
    let _pool = recorder.default_capture(&request(2));
    assert_eq!(start_error(&mut recorder), "no readback");
    let board = bench.board();
    assert!(board.log.contains(&"pulses on".to_owned()));
    assert!(!board.pulses_running);
    // The failed Start emitted pulses without final image counts. A
    // fresh acquisition must wait for possible transfers to finish.
    recorder.begin_capture(START);
    bench.wait_for_board("the next acquisition", |board| {
        board.calls(Step::StartAcquisition) == 2
    });
    assert!(before_start.elapsed() >= QuietBoundaries::LATEST_IMAGE);
    recorder.wait_until_started();
    close(recorder);
}

#[test]
fn a_failed_start_with_a_failed_stop_forbids_another_start_and_survives_close() {
    for more_failures in [false, true] {
        let bench = Bench::new();
        let mut faults = vec![
            fail(Step::StartTriggers, "start refused").times(1),
            fail(Step::StopAcquisition, "still acquiring").times(1),
        ];
        if more_failures {
            faults.push(fail(
                Step::StopAcquisition,
                &format!("retry failed {}", "界".repeat(900)),
            ));
            faults.push(fail(Step::Close, "close failed"));
        }
        let mut recorder = with_faults(&bench, faults);
        let _pool = recorder.default_capture(&request(2));
        assert_eq!(
            recorder.next(),
            FromCameras::Started(
                1,
                Err(CameraError::failed(
                    "start refused, and then still acquiring"
                ))
            )
        );
        recorder.begin_capture(START);
        assert!(matches!(
            recorder.next(),
            FromCameras::Started(2, Err(CameraError::NotPossibleNow(_)))
        ));
        let board = bench.board();
        assert_eq!(board.calls(Step::StartAcquisition), 1);
        assert_eq!(board.calls(Step::StopAcquisition), 1);

        recorder.send(ToCameras::Close);
        let messages = recorder.until_end();
        let report = closed(&messages);
        assert!(report.outputs_are_safe());
        assert_eq!(recorder.reason(), Some(ExitReason::Finished));
        let board = bench.board();
        assert_eq!(board.calls(Step::StopAcquisition), 2);
        assert_eq!(board.calls(Step::Close), 1);
        assert!(board.is_safe());
        if more_failures {
            let error = report.released.as_ref().unwrap_err().to_string();
            for detail in ["still acquiring", "retry failed", "close failed"] {
                assert!(error.contains(detail), "{error}");
            }
        } else {
            assert!(board.closed);
            assert_eq!(report.released, Err(CameraError::failed("still acquiring")));
        }
    }
}

#[test]
fn closing_an_active_capture_leaves_the_link_quiet_for_the_next_process() {
    let bench = Bench::new();
    let mut recorder = with_faults(&bench, []);
    let pool = recorder.default_capture(&request(1));
    recorder.group(&pool);
    let before_close = Instant::now();
    recorder.send(ToCameras::Close);
    let messages = recorder.until_end();
    let report = closed(&messages);
    assert!(report.outputs_are_safe() && report.released.is_ok());
    assert!(before_close.elapsed() >= QuietBoundaries::LATEST_IMAGE);
    assert!(bench.board().is_safe());
    assert_eq!(recorder.reason(), Some(ExitReason::Finished));
}

/// A new process can take over as soon as Close has succeeded. It has
/// no access to the transfer deadline of the failed capture.
#[test]
fn close_after_a_failed_start_protects_the_next_process() {
    let bench = Bench::new();
    let started = fail(Step::StartTriggers, "no readback").after_effect();
    let mut recorder = with_faults(&bench, [started]);
    let before_start = Instant::now();
    let _pool = recorder.default_capture(&request(2));
    assert_eq!(start_error(&mut recorder), "no readback");
    let board = bench.board();
    assert!(board.log.contains(&"pulses on".to_owned()));
    assert!(!board.pulses_running);
    close(recorder);
    assert!(before_start.elapsed() >= QuietBoundaries::LATEST_IMAGE);
}

/// The first image fails before the call that starts the pulses has returned.
#[test]
fn a_capture_that_fails_while_the_pulses_start_is_an_error_of_the_start() {
    let bench = Bench::new();
    let slow = Fault::Slow(Duration::from_millis(200));
    let first = Step::TakeImage {
        camera: Camera1,
        pulse: 1,
    };
    let started = PlannedFault::new(Step::StartTriggers, slow).after_effect();
    let mut recorder = with_faults(&bench, [started, fail(first, "no image")]);
    let _pool = recorder.default_capture(&request(1));
    assert_eq!(start_error(&mut recorder), "no image");
    let board = bench.board();
    assert!(board.log.contains(&"pulses on".to_owned()));
    assert!(!board.pulses_running);
    close(recorder);
}

/// A slow readback keeps Start pending while the first groups arrive.
/// With every camera affected there is no Group to tell of these images.
#[test]
fn a_failed_start_names_every_damaged_image() {
    for pulse in 1..=3 {
        let bench = Bench::new();
        let slow = Fault::Slow(Duration::from_millis(200));
        let started = PlannedFault::new(Step::StartTriggers, slow).after_effect();
        let corrupt = [Camera1, Camera2].map(|camera| Incident::CorruptImage { camera, pulse });
        let mut recorder = Recorder::start(Script {
            faults: vec![started],
            incidents: corrupt.into(),
            ..bench.script()
        });
        let _pool = recorder.default_capture(&request(2));
        for _ in 1..pulse {
            assert!(matches!(recorder.next(), FromCameras::Group(..)));
        }
        let answer = recorder.next();
        let FromCameras::Started(1, Err(CameraError::Failed(text))) = answer else {
            panic!("unexpected {answer:?}");
        };
        for camera in [Camera1, Camera2] {
            assert!(text.contains(&format!("{camera} image {pulse}")), "{text}");
        }
        assert!(!bench.board().pulses_running);
        close(recorder);
    }
}

#[test]
fn a_failed_start_leaves_room_for_the_last_camera_after_a_long_error() {
    let bench = Bench::new();
    let faults = CameraName::ALL.map(|camera| {
        let first = Step::TakeImage { camera, pulse: 1 };
        let reason = format!("buffer {camera} {}", "—".repeat(700));
        fail(first, &reason)
    });
    let mut recorder = with_faults(&bench, faults);
    let _pool = recorder.default_capture(&request(4));
    let text = start_error(&mut recorder);
    assert!(text.len() <= 2000);
    for camera in CameraName::ALL {
        assert!(
            text.contains(&format!("{camera} image number unknown")),
            "{text}"
        );
        assert!(text.contains(&format!("buffer {camera}")), "{text}");
    }
    assert!(!bench.board().pulses_running);
    close(recorder);
}

#[test]
fn an_opening_that_leaves_the_outputs_unknown_ends_the_process() {
    let bench = Bench::new();
    bench.leave_outputs_on();
    let mut recorder = with_faults(&bench, [fail(Step::Open, "lost").after_effect()]);
    recorder.send(ToCameras::Open(request(2)));
    let messages = recorder.until_end();
    let error = CameraError::Failed("lost".to_owned());
    assert_eq!(messages[0], FromCameras::Opened(Err(error.into())));
    assert!(!closed(&messages).outputs_are_safe());
    assert_eq!(recorder.reason(), Some(ExitReason::OutputsUnknown));
}

#[test]
fn pulses_that_cannot_be_stopped_end_the_process_with_that_reason() {
    let bench = Bench::new();
    let stuck = fail(Step::StopTriggers, "no answer");
    let started = fail(Step::StartTriggers, "no readback").after_effect();
    let mut recorder = with_faults(&bench, [started, stuck.clone()]);
    let _pool = recorder.default_capture(&request(2));
    assert_eq!(
        start_error(&mut recorder),
        "no readback, and the pulses may still run because no answer"
    );
    let failed = Err(CameraError::Failed("no answer".to_owned()));
    let messages = recorder.until_end();
    assert_eq!(closed(&messages).triggers_stopped, failed);
    assert_eq!(recorder.reason(), Some(ExitReason::OutputsUnknown));
    assert!(bench.board().pulses_running);

    let bench = Bench::new();
    let mut recorder = with_faults(&bench, [stuck]);
    let _pool = recorder.default_capture(&request(2));
    recorder.wait_until_started();
    recorder.send(ToCameras::Stop(STOP));
    let messages = recorder.until_end();
    let end = messages.into_iter().find_map(|message| match message {
        FromCameras::Stopped(_, result) => result.ok(),
        _ => None,
    });
    let end = end.unwrap();
    assert_eq!(end.triggers_stopped, failed);
    // The process had no time for a second reading.
    assert_eq!(end.boundaries.earlier, None);
    assert!(end.boundaries.later.pulse_count.is_ok());
    assert_eq!(recorder.reason(), Some(ExitReason::OutputsUnknown));
}

#[test]
fn a_failed_lowering_is_tried_again_before_the_next_pulse() {
    let bench = Bench::new();
    let mut recorder = with_faults(&bench, [fail(Step::LowerAcknowledgement, "busy").times(2)]);
    recorder.open(&request(2));
    recorder.raise_acknowledgement(Duration::from_millis(5));
    let first = recorder.next();
    assert!(matches!(first, FromCameras::AcknowledgementRaised(Ok(_))));
    // The next request can arrive during the pulse or after its end. In both cases
    // the output does not go from high to high.
    recorder.raise_acknowledgement(FOREVER);
    loop {
        match recorder.next() {
            FromCameras::AcknowledgementLowered(Ok(_)) => {}
            FromCameras::AcknowledgementRaised(Ok(_)) => break,
            FromCameras::AcknowledgementRaised(Err(SwitchError {
                error: CameraError::NotPossibleNow(_),
                timing: None,
            })) => {
                recorder.raise_acknowledgement(FOREVER);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    let levels = bench.board().log;
    let levels = levels
        .iter()
        .filter(|line| line.starts_with("acknowledgement"));
    let levels: Vec<_> = levels.map(|line| line.ends_with("high")).collect();
    // Low at the opening, and then two pulses.
    assert_eq!(levels, [false, true, false, true]);
}

#[test]
fn an_acknowledgement_that_stays_high_ends_the_process_with_that_reason() {
    let bench = Bench::new();
    let mut recorder = with_faults(&bench, [fail(Step::LowerAcknowledgement, "stuck")]);
    recorder.open(&request(2));
    recorder.raise_acknowledgement(Duration::from_millis(1));
    assert!(matches!(
        recorder.next(),
        FromCameras::AcknowledgementRaised(Ok(_))
    ));
    let stuck = || CameraError::Failed("stuck".to_owned());
    let FromCameras::AcknowledgementLowered(Err(failure)) = recorder.next() else {
        panic!("no lowering failure");
    };
    assert_eq!(failure.error, stuck());
    let low = failure.timing.unwrap();
    assert!(low.completed > low.started);
    recorder.raise_acknowledgement(Duration::from_millis(1));
    let messages = recorder.until_end();
    let raised = |message: &_| matches!(message, FromCameras::AcknowledgementRaised(Ok(_)));
    assert!(!messages.iter().any(raised), "{messages:?}");
    assert_eq!(closed(&messages).acknowledgement_low, Err(stuck()));
    assert_eq!(recorder.reason(), Some(ExitReason::OutputsUnknown));
}

#[test]
fn an_acknowledgement_raised_without_a_readback_is_lowered_at_once() {
    let bench = Bench::new();
    let raised = fail(Step::RaiseAcknowledgement, "no readback").after_effect();
    let mut recorder = with_faults(&bench, [raised]);
    recorder.open(&request(2));
    recorder.raise_acknowledgement(FOREVER);
    let error = CameraError::Failed("no readback".to_owned());
    let FromCameras::AcknowledgementRaised(Err(failure)) = recorder.next() else {
        panic!("no raising failure");
    };
    assert_eq!(failure.error, error);
    assert!(failure.timing.is_some());
    let lowered = recorder.next();
    assert!(matches!(
        lowered,
        FromCameras::AcknowledgementLowered(Ok(_))
    ));
    assert!(!bench.board().acknowledgement_high);
    close(recorder);
}

#[test]
fn every_pulse_is_lowered_once_and_by_its_own_end() {
    let bench = Bench::new();
    let mut recorder = Recorder::start(bench.script());
    let _pool = recorder.default_capture(&request(2));
    let mut acknowledgements = Vec::new();
    let mut note = |messages: Vec<FromCameras>| {
        for message in messages {
            match message {
                FromCameras::AcknowledgementRaised(Ok(_)) => acknowledgements.push("raised"),
                FromCameras::AcknowledgementLowered(Ok(_)) => acknowledgements.push("lowered"),
                FromCameras::Started(_, Ok(_)) | FromCameras::Group(..) => {}
                other => panic!("unexpected {other:?}"),
            }
        }
    };
    // Without a pulse, and after one that has ended by itself.
    recorder.send(ToCameras::LowerAcknowledgement);
    recorder.raise_acknowledgement(Duration::from_millis(1));
    thread::sleep(Duration::from_millis(50));
    note(recorder.until_now());
    recorder.send(ToCameras::LowerAcknowledgement);
    // The end of this one is forgotten when it is lowered early.
    recorder.raise_acknowledgement(Duration::from_millis(80));
    recorder.send(ToCameras::LowerAcknowledgement);
    thread::sleep(Duration::from_millis(20));
    note(recorder.until_now());
    recorder.raise_acknowledgement(FOREVER);
    thread::sleep(Duration::from_millis(200));
    note(recorder.until_now());
    assert!(bench.board().acknowledgement_high);
    recorder.send(ToCameras::Close);
    let mut rest = recorder.until_end();
    rest.retain(|message| {
        use FromCameras::{Closed, Counters, LinkErrors, Pulses};
        !matches!(
            message,
            Counters(..) | Pulses(..) | LinkErrors(..) | Closed(_)
        )
    });
    note(rest);
    assert_eq!(acknowledgements, ["raised", "lowered"].repeat(3));
}

/// Without more slots the fault does not come before the start is answered.
fn fault_after_the_start(recorder: &mut Recorder, pool: &ImagePool) {
    let mut has_started = false;
    loop {
        match recorder.next() {
            FromCameras::Fault(..) => return,
            FromCameras::Started(_, Ok(_)) => has_started = true,
            FromCameras::Group(_, group) => drop(accept(pool, group)),
            other => panic!("unexpected {other:?}"),
        }
        if has_started {
            recorder.grant(pool);
        }
    }
}

/// The recorder is healthy and in no hurry, so nothing else would ever end this.
#[test]
fn switching_off_that_hangs_ends_the_process_whoever_asked_for_it() {
    let hang = |step| [PlannedFault::new(step, Fault::Hang).times(1)];
    let limit = SWITCH_OFF_LIMIT + ENDING_LIMIT + Duration::from_secs(5);
    let end = |bench: &Bench, mut recorder: Recorder| {
        let begin = Instant::now();
        // It reads all the time, and the counters go on.
        while recorder.receive_if_any().is_some() {
            assert!(begin.elapsed() < limit, "the process goes on");
        }
        assert!(bench.board().is_safe());
        assert_eq!(recorder.reason(), Some(ExitReason::Hung));
    };
    // The process itself stops the pulses after a fault.
    let bench = Bench::new();
    let mut recorder = Recorder::start(Script {
        faults: hang(Step::StopTriggers).into(),
        incidents: vec![Incident::CorruptImage {
            camera: Camera2,
            pulse: 15,
        }],
        ..bench.script()
    });
    let pool = recorder.capture(&request(2), 7, START);
    fault_after_the_start(&mut recorder, &pool);
    assert!(bench.board().pulses_running);
    end(&bench, recorder);

    // And it ends each pulse of the acknowledgement.
    let bench = Bench::new();
    let mut recorder = with_faults(&bench, hang(Step::LowerAcknowledgement));
    recorder.open(&request(2));
    recorder.raise_acknowledgement(Duration::from_millis(5));
    end(&bench, recorder);
}

/// Its pulse would never end, because its length counts from the return of the call. No
/// message is missing, so the recorder has no reason to do anything.
#[test]
fn raising_the_acknowledgement_that_hangs_ends_the_process() {
    let bench = Bench::new();
    let hang = PlannedFault::new(Step::RaiseAcknowledgement, Fault::Hang);
    let mut recorder = with_faults(&bench, [hang.after_effect()]);
    recorder.open(&request(2));
    recorder.raise_acknowledgement(Duration::from_millis(1));
    bench.wait_for_board("a high output", |board| board.acknowledgement_high);
    let begin = Instant::now();
    while recorder.receive_if_any().is_some() {
        let limit = SWITCH_OFF_LIMIT + ENDING_LIMIT + Duration::from_secs(5);
        assert!(begin.elapsed() < limit, "the process goes on");
    }
    assert!(bench.board().is_safe());
    // The call that hangs could still raise it.
    assert_eq!(recorder.reason(), Some(ExitReason::OutputsUnknown));
}

/// The call that hangs keeps its thread, and with it the capture, although the output is off.
#[test]
fn a_switch_off_that_succeeds_does_not_hide_one_that_hangs() {
    let bench = Bench::new();
    let hang = PlannedFault::new(Step::StopTriggers, Fault::Hang).times(1);
    let mut recorder = Recorder::start(Script {
        faults: vec![hang],
        incidents: vec![Incident::CorruptImage {
            camera: Camera2,
            pulse: 15,
        }],
        ..bench.script()
    });
    let pool = recorder.capture(&request(2), 7, START);
    fault_after_the_start(&mut recorder, &pool);
    bench.wait_for_board("the call that hangs", |board| {
        board.has_begun(Step::StopTriggers)
    });
    recorder.send(ToCameras::Stop(StopCapture {
        limit: Duration::from_millis(30),
    }));
    recorder.send(ToCameras::Close);
    bench.wait_for_board("the end of the pulses", |board| !board.pulses_running);
    let begin = Instant::now();
    while recorder.receive_if_any().is_some() {
        let limit = SWITCH_OFF_LIMIT + ENDING_LIMIT + Duration::from_secs(5);
        assert!(begin.elapsed() < limit, "the process goes on");
    }
    assert_eq!(recorder.reason(), Some(ExitReason::Hung));
}

/// It must not stay high because of a call that has nothing to do with it.
#[test]
fn closing_lowers_the_acknowledgement_whatever_the_acquisition_does() {
    let hang = || [PlannedFault::new(Step::StopAcquisition, Fault::Hang)];
    let hangs = |board: &Board| board.has_begun(Step::StopAcquisition);
    // The call that hangs belongs to the close, or to a stop from before.
    for stop_first in [false, true] {
        let bench = Bench::new();
        let mut recorder = with_faults(&bench, hang());
        let _pool = recorder.default_capture(&request(2));
        recorder.wait_until_started();
        recorder.raise_acknowledgement(FOREVER);
        bench.wait_for_board("a high output", |board| board.acknowledgement_high);
        if stop_first {
            recorder.send(ToCameras::Stop(STOP));
            bench.wait_for_board("the stop", hangs);
        }
        let begin = Instant::now();
        recorder.send(ToCameras::Close);
        bench.wait_for_board("a low output", |board| !board.acknowledgement_high);
        // The process lowers it as well when it gives up, but that takes far longer.
        assert!(begin.elapsed() < Duration::from_secs(3));
        bench.wait_for_board("the call that hangs", hangs);
        // Nothing raises it again.
        recorder.raise_acknowledgement(FOREVER);
        thread::sleep(Duration::from_millis(250));
        assert!(!bench.board().acknowledgement_high);
        assert!(recorder.process.try_wait().unwrap().is_none());
    }
}

#[test]
fn closing_during_a_restart_prevents_new_frame_triggers() {
    let bench = Bench::new();
    let slow = Fault::Slow(Duration::from_millis(500));
    let restart = PlannedFault::new(Step::StartAcquisition, slow).after(1);
    let mut recorder = with_faults(&bench, [restart]);
    let pool = recorder.default_capture(&request(1));
    recorder.group(&pool);
    let (_, end) = crate::stop(&mut recorder, &pool);
    assert!(end.boundaries.settled());
    recorder.grant(&pool);
    recorder.begin_capture(START);

    // Close arrives after the restart has entered the driver, before it
    // can finish its baseline and turn on the Frame Triggers.
    bench.wait_for_board("the second acquisition", |board| {
        board.calls(Step::StartAcquisition) == 2
    });
    recorder.send(ToCameras::Close);
    let messages = recorder.until_end();
    assert_eq!(bench.board().calls(Step::StartTriggers), 1);
    assert!(messages.iter().any(|message| matches!(
        message,
        FromCameras::Started(2, Err(CameraError::NotPossibleNow(_)))
    )));
    let report = closed(&messages);
    assert!(report.outputs_are_safe() && report.released.is_ok());
    assert_eq!(recorder.reason(), Some(ExitReason::Finished));
}

/// The request to close overtakes a pulse that waits because lowering the one before is slow.
#[test]
fn a_pulse_that_waits_is_not_raised_after_the_request_to_close() {
    let bench = Bench::new();
    let slow = Fault::Slow(Duration::from_millis(500));
    let lowering = PlannedFault::new(Step::LowerAcknowledgement, slow);
    let mut recorder = with_faults(&bench, [lowering.after_effect()]);
    recorder.open(&request(2));
    recorder.raise_acknowledgement(FOREVER);
    let raised = recorder.next();
    assert!(matches!(raised, FromCameras::AcknowledgementRaised(Ok(_))));
    recorder.send(ToCameras::LowerAcknowledgement);
    bench.wait_for_board("a low output", |board| !board.acknowledgement_high);
    recorder.raise_acknowledgement(FOREVER);
    recorder.send(ToCameras::Close);
    let messages = recorder.until_end();
    let refused = |message: &_| {
        matches!(
            message,
            FromCameras::AcknowledgementRaised(Err(SwitchError {
                error: CameraError::NotPossibleNow(_),
                timing: None
            }))
        )
    };
    assert!(messages.iter().any(refused), "{messages:?}");
    let raised = bench.board().log;
    let raised = raised.iter().filter(|line| *line == "acknowledgement high");
    assert_eq!(raised.count(), 1);
}
