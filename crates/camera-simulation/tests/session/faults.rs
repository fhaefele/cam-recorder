//! Sessions in which cameras, the board or the camera process fail.

use std::{process::Command, time::Duration};

use cam_recorder_camera_simulation::{Fault, Incident, PlannedFault, Step};
use cam_recorder_camera_supervisor::Limits as CameraLimits;
use cam_recorder_events::{AcknowledgementPhase, EventBody, FaultEvidence, FrameStatus};
use cam_recorder_model::CameraName::{Camera1, Camera2};
use cam_recorder_recording::Recording;
use cam_recorder_requests::StopCause;
use cam_recorder_run_report::Outcome;
use cam_recorder_session::Limits;

use crate::rig::{Done, Setup};

/// What `is_it` says about the faults of the log, which come before the end.
fn has_fault(done: &Done, is_it: impl Fn(&FaultEvidence) -> bool) -> bool {
    let mut events = done.events.iter();
    events.any(|event| {
        matches!(&event.body, EventBody::IntegrityFault(event) if is_it(&event.fault.evidence))
    })
}

/// Runs a test for both values of `auto_recovery`, because a fault ends an open window at once
/// with one of them only.
fn both(test: impl Fn(&Setup)) {
    for auto_recovery in [false, true] {
        test(&Setup {
            auto_recovery,
            ..Setup::default()
        });
    }
}

fn with(base: &Setup, incidents: Vec<Incident>) -> Setup {
    Setup {
        incidents,
        ..base.clone()
    }
}

/// A session that ends by itself, because `setup` has a fault. Somebody asks for a recording
/// as soon as that is possible.
fn fails(setup: Setup) -> Done {
    let done = setup.run(|operator| {
        operator.wait_until("armed or the end", |body| match body {
            EventBody::Lifecycle(event) => event.state.as_str() == "armed",
            EventBody::ShutdownRequested(_) | EventBody::AcquisitionStopped(_) => true,
            _ => false,
        });
        operator.press();
    });
    done.assert_sound();
    assert!(done.outcome.problem.is_some(), "{}", done.log());
    assert_eq!(done.report.outcome(), Outcome::Explained);
    done
}

/// Keep the first call in the driver past the one second limit for the baseline.
fn delayed_image_call() -> PlannedFault {
    let step = Step::WaitImage {
        camera: Camera1,
        taken: 0,
    };
    PlannedFault::new(step, Fault::Slow(Duration::from_millis(1600)))
}

fn starts(done: &Done) -> usize {
    done.board
        .log
        .iter()
        .filter(|line| *line == "begin StartAcquisition")
        .count()
}

#[test]
fn an_unsettled_baseline_gets_one_fresh_acquisition_after_a_verified_stop() {
    let done = Setup {
        faults: vec![delayed_image_call().times(1)],
        ..Setup::default()
    }
    .run(|operator| {
        operator.record();
        operator.stop(StopCause::CtrlC);
    });
    done.assert_sound();
    assert_eq!(done.outcome.problem, None);
    assert_eq!(done.outcome.summary.saved_valid, 1);
    assert_eq!(starts(&done), 2);
    let calls = done.board.log.iter().map(String::as_str);
    let calls = calls
        .filter(|line| {
            matches!(
                *line,
                "begin StartAcquisition" | "begin StopAcquisition" | "pulses off" | "pulses on"
            )
        })
        .skip_while(|line| *line != "begin StartAcquisition");
    assert_eq!(
        calls.take(5).collect::<Vec<_>>(),
        [
            "begin StartAcquisition",
            "pulses off",
            "begin StopAcquisition",
            "begin StartAcquisition",
            "pulses on",
        ]
    );
}

fn refused_start(setup: Setup) -> Done {
    let done = setup.run(|operator| {
        let event = operator.wait_until("armed or stopped", |body| match body {
            EventBody::Lifecycle(event) => event.state.as_str() == "armed",
            EventBody::AcquisitionStopped(_) => true,
            _ => false,
        });
        if matches!(event.body, EventBody::Lifecycle(_)) {
            operator.stop(StopCause::CtrlC);
        }
    });
    done.assert_sound();
    assert!(done.outcome.problem.is_some(), "{}", done.log());
    assert!(!done.board.has_begun(Step::StartTriggers));
    done
}

#[test]
fn a_second_unsettled_baseline_ends_the_session_without_pulses() {
    let done = refused_start(Setup {
        faults: vec![delayed_image_call()],
        ..Setup::default()
    });
    assert_eq!(starts(&done), 2);
    assert!(
        done.outcome
            .problem
            .unwrap()
            .message
            .contains("initial counts")
    );
}

#[test]
fn a_failed_stop_or_stale_image_forbids_another_acquisition() {
    let refuse = |step| PlannedFault::new(step, Fault::Fail("refused".into()));
    let stale = Incident::StrayImage {
        camera: Camera1,
        after: Duration::ZERO,
    };
    let taking = Step::TakeImage {
        camera: Camera1,
        pulse: 0,
    };
    let late = PlannedFault::new(taking, Fault::Slow(Duration::from_millis(1600)));
    for (incidents, faults) in [
        (
            vec![],
            vec![delayed_image_call(), refuse(Step::StopTriggers)],
        ),
        (
            vec![],
            vec![delayed_image_call(), refuse(Step::StopAcquisition)],
        ),
        (vec![stale], vec![late]),
        (vec![], vec![refuse(Step::StartAcquisition)]),
    ] {
        let done = refused_start(Setup {
            incidents,
            faults,
            ..Setup::default()
        });
        assert_eq!(starts(&done), 1, "{:?}", done.board.log);
    }
}

/// Its images come without a gap, so only the comparison with the pulses finds it.
#[test]
fn a_camera_that_answers_every_second_pulse_ends_the_session_with_a_clear_message() {
    both(|base| {
        for cameras in [2, 3] {
            let done = fails(Setup {
                cameras,
                ..with(base, vec![Incident::HalfRate])
            });
            let problem = done.outcome.problem.as_ref().unwrap();
            let advice = "was not ready for the trigger. Use a shorter exposure or a lower rate.";
            assert!(problem.message.contains(advice), "{}", problem.message);
            assert_eq!(done.outcome.summary.saved_valid, 0);
            let is_skip = |fault: &FaultEvidence| {
                matches!(fault, FaultEvidence::SkippedFrameTriggers(skipped)
                if skipped.generated_frame_triggers > skipped.delivered_frames)
            };
            assert!(has_fault(&done, is_skip));
        }
    });
}

#[test]
fn a_trigger_that_does_not_reach_a_camera_asks_for_its_cable() {
    both(|base| {
        // The window has to be open when it happens. A recording from before that is right.
        let done = fails(Setup {
            post: 100,
            ..with(
                base,
                vec![Incident::SkippedPulse {
                    camera: Camera2,
                    pulse: 60,
                }],
            )
        });
        let problem = done.outcome.problem.as_ref().unwrap();
        let advice = "Check cable, connector and port of camera SYN-2.";
        assert!(problem.message.contains(advice), "{}", problem.message);
        assert_eq!(done.outcome.summary.saved_valid, 0);
    });
}

#[test]
fn nothing_is_accepted_from_cameras_that_never_deliver() {
    both(|base| {
        for camera in [Camera1, Camera2] {
            let done = fails(with(
                base,
                vec![Incident::Silent {
                    camera,
                    from_pulse: 1,
                }],
            ));
            assert_eq!(done.outcome.summary.accepted(), 0);
            let problem = done.outcome.problem.as_ref().unwrap();
            assert!(
                problem.message.contains(&camera.to_string()),
                "{}",
                problem.message
            );
        }
    });
}

#[test]
fn images_that_are_lost_or_damaged_never_give_a_valid_recording() {
    both(|base| {
        let incidents = [
            (
                "SYN-2",
                Incident::LostImage {
                    camera: Camera2,
                    pulse: 50,
                },
            ),
            (
                "SYN-1",
                Incident::CorruptImage {
                    camera: Camera1,
                    pulse: 50,
                },
            ),
            (
                "SYN-1",
                Incident::ShortImage {
                    camera: Camera1,
                    pulse: 50,
                },
            ),
            (
                "SYN-2",
                Incident::Silent {
                    camera: Camera2,
                    from_pulse: 50,
                },
            ),
            (
                "SYN-1",
                Incident::SkippedPulse {
                    camera: Camera1,
                    pulse: 50,
                },
            ),
        ];
        for (serial, incident) in incidents {
            // The pairing has settled after about 34 groups, and the window is open for long.
            let done = fails(Setup {
                post: 100,
                ..with(base, vec![incident])
            });
            assert_eq!(done.outcome.summary.accepted(), 1, "{}", done.log());
            assert_eq!(done.outcome.summary.saved_valid, 0);
            let problem = &done.outcome.problem.as_ref().unwrap().message;
            assert!(problem.contains(serial), "{problem}");
        }
    });
}

/// The camera process sends nothing more, so the window cannot become full.
#[test]
fn damaged_images_end_an_open_window_at_once() {
    // At 20 Hz the ten driver buffers cover 500 ms of scheduling delay.
    // After five settling groups and five pre-trigger frames there are still
    // fifteen periods for the operator to start the recording.
    const DAMAGED_PULSE: u64 = 25;
    both(|base| {
        let damage = |camera| Incident::CorruptImage {
            camera,
            pulse: DAMAGED_PULSE,
        };
        for (damaged, extra_pulses) in [
            (vec![Camera1], false),
            (vec![Camera1, Camera2], false),
            (vec![Camera1], true),
        ] {
            let mut setup = Setup {
                rate_hz: 20,
                post: 100,
                incidents: damaged.iter().copied().map(damage).collect(),
                ..base.clone()
            };
            if extra_pulses {
                // Three more periods between the reader giving up and the
                // generator switching off leave images waiting in the driver.
                setup.faults.push(PlannedFault::new(
                    Step::StopTriggers,
                    Fault::Slow(Duration::from_millis(150)),
                ));
            }
            let done = fails(setup);
            for (camera, id) in [(Camera1, "SYN-1"), (Camera2, "SYN-2")] {
                let corrupt = has_fault(&done, |fault| {
                    matches!(
                        fault,
                        FaultEvidence::FailedObservation(frame)
                            if frame.camera_id == id && frame.frame_id == Some(DAMAGED_PULSE)
                                && frame.status == FrameStatus::Corrupt
                    )
                });
                assert_eq!(corrupt, damaged.contains(&camera), "{id}: {}", done.log());
            }
            assert!(done.board.is_safe());
            assert!(
                done.events.iter().any(|event| matches!(
                    &event.body,
                    EventBody::AcquisitionStopped(end) if end.frame_triggers_stopped == Some(true)
                        && (!extra_pulses || end.ready_frame_counts.as_ref()
                            .is_some_and(|counts| counts.values().any(|&count| count > 0)))
                )),
                "{}",
                done.log()
            );
            let summary = &done.outcome.summary;
            assert_eq!(
                (summary.accepted(), summary.saved_valid, summary.incomplete),
                (1, 0, 1),
                "{}",
                done.log()
            );
            assert!(!done.log().contains("pulse counter"), "{}", done.log());
            let time = |name| {
                let at = done.position(name, |body| body.name() == name);
                done.events[at].monotonic_ns.0
            };
            let waited = time("acquisition-stopped") - time("integrity-fault");
            assert!(waited < 2_000_000_000, "{waited} ns");
        }
    });
}

#[test]
fn an_image_that_is_lost_after_the_last_pulse_is_noticed() {
    both(|base| {
        let done = with(base, vec![Incident::LostAfterStop { camera: Camera1 }]).run(|operator| {
            operator.wait_until_armed();
            operator.press();
            operator.wait_for("request");
            operator.stop(StopCause::CtrlC);
        });
        done.assert_sound();
        assert!(done.count("integrity-fault") > 0, "{}", done.log());
        // The counts of the end do not fit either, but they do not say what happened.
        let reason = "images were lost after the last one that arrived";
        assert!(done.log().contains(reason), "{}", done.log());
        assert!(done.outcome.problem.is_some());
    });
}

/// #36: nobody else reports a counter that is not read any more.
#[test]
fn a_pulse_counter_that_cannot_be_read_ends_the_session() {
    both(|base| {
        let limits = Limits {
            counters: Duration::from_millis(1200),
            ..Limits::default()
        };
        const GOOD_READS: u32 = 40;
        let hang = PlannedFault::new(Step::ReadPulseCount, Fault::Hang).after(GOOD_READS);
        let setups = [
            with(base, vec![Incident::NoPulseCount]),
            Setup {
                faults: vec![hang],
                ..base.clone()
            },
            // Its messages come every millisecond, whatever the counter does.
            Setup {
                front: true,
                ..with(base, vec![Incident::NoPulseCount])
            },
        ];
        for setup in setups {
            let hangs = !setup.faults.is_empty();
            // At 20 Hz the ten driver buffers cover a 500 ms scheduling pause.
            // Pulse reads are 0.618 periods apart. Keep the recording open
            // through the first 40 reads and the subsequent 1.2 s timeout.
            let done = fails(Setup {
                rate_hz: 20,
                post: 100,
                limits: limits.clone(),
                ..setup
            });
            if hangs {
                assert!(done.board.calls(Step::ReadPulseCount) > GOOD_READS as usize);
            }
            assert_eq!(done.outcome.summary.saved_valid, 0);
            // The board report also reads the pulse counter. Either can time out.
            let message = &done.outcome.problem.as_ref().unwrap().message;
            assert!(message.contains("could not be read for 1.2 s"), "{message}");
            assert!(!message.contains("front input"), "{message}");
        }
    });
}

/// The driver can take long for the first look at the input, or hang in it.
#[test]
fn a_front_input_that_nobody_looks_at_makes_no_session_eligible() {
    both(|base| {
        let is_eligible = |body: &EventBody| matches!(body, EventBody::TriggerEligibility(event) if event.eligible);
        let look = |fault| Setup {
            keyboard: false,
            front: true,
            faults: vec![PlannedFault::new(Step::ReadFrontInput, fault).times(1)],
            limits: Limits {
                counters: Duration::from_millis(1500),
                ..Limits::default()
            },
            ..base.clone()
        };
        let slow = Duration::from_millis(1000);
        let done = look(Fault::Slow(slow)).run(move |operator| {
            operator.wait_until("eligible", is_eligible);
            operator.stop(StopCause::CtrlC);
        });
        done.assert_sound();
        assert_eq!(done.outcome.problem, None);
        let ready = &done.events[done.position("eligible", is_eligible)];
        let waited = ready.monotonic_ns.0 - done.events[0].monotonic_ns.0;
        assert!(u128::from(waited) >= slow.as_nanos(), "{}", done.log());

        let done = look(Fault::Hang).run(|operator| {
            operator.wait_for("acquisition-stopped");
        });
        assert!(!done.events.iter().any(|event| is_eligible(&event.body)));
        let problem = done.outcome.problem.unwrap();
        assert!(
            problem.message.starts_with("The front input"),
            "{problem:?}"
        );
    });
}

/// Somebody has to look at the hardware, whatever else went wrong.
#[test]
fn outputs_that_may_be_switched_on_are_the_first_problem() {
    both(|base| {
        let fail = |step| PlannedFault::new(step, Fault::Fail("synthetic refusal".into()));
        let damaged = Incident::CorruptImage {
            camera: Camera1,
            pulse: 60,
        };
        let clean_up = Step::CleanUp;
        for (step, incidents, earlier) in [
            (Step::GroundTriggerOutput, vec![], None),
            (
                Step::GroundTriggerOutput,
                vec![damaged],
                Some("Camera SYN-1: failed frame observation ("),
            ),
            (Step::LowerAcknowledgement, vec![], None),
        ] {
            let mut faults = vec![fail(step), fail(clean_up)];
            if earlier.is_none() {
                faults.push(fail(Step::MakeSafe).after(1));
            }
            let done = Setup {
                faults,
                incidents,
                ..base.clone()
            }
            .run(|operator| {
                operator.wait_until_armed();
                operator.press();
                operator.wait_for("request");
                std::thread::sleep(Duration::from_millis(600));
                operator.stop(StopCause::CtrlC);
            });
            done.assert_sound();
            let problem = done.outcome.problem.as_ref().unwrap();
            assert_eq!(problem.kind.as_str(), "hardware", "{problem:?}");
            assert!(problem.message.contains("outputs"), "{}", problem.message);
            if let Some(earlier) = earlier {
                assert!(problem.message.contains(earlier), "{}", problem.message);
            }
            let is_logged = done.events.iter().any(|event| {
            matches!(&event.body, EventBody::Failure(failure) if failure.message == problem.message)
        });
            assert!(is_logged, "{}", done.log());
        }
    });
}

/// Case a of the second review of #41, for the camera process.
#[test]
fn a_camera_process_that_ends_or_hangs_leaves_a_fault_in_the_log_and_the_outputs_safe() {
    both(|base| {
        let limit = Duration::from_millis(1500);
        let take = Step::TakeImage {
            camera: Camera1,
            pulse: 60,
        };
        for fault in [Fault::Crash, Fault::Panic, Fault::Hang, Fault::HangWithLock] {
            let done = fails(Setup {
                post: 200,
                faults: vec![PlannedFault::new(take, fault.clone())],
                camera_limits: CameraLimits {
                    group: limit,
                    stop: limit,
                    acknowledgement: limit,
                    close: limit,
                    ..CameraLimits::default()
                },
                ..base.clone()
            });
            let summary = &done.outcome.summary;
            assert_eq!(
                (summary.accepted(), summary.incomplete),
                (1, 1),
                "{fault:?}"
            );
            let fault = done.position("fault", |body| body.name() == "integrity-fault");
            let end = done.position("end", |body| body.name() == "shutdown-complete");
            assert!(fault < end);
        }
    });
}

#[test]
fn a_recording_that_was_complete_before_the_camera_process_was_killed_is_kept() {
    both(|base| {
        let done = base.clone().run(|operator| {
            operator.record();
            operator.press();
            operator.wait_for("request");
            let id = operator.camera_process.to_string();
            let killed = Command::new("kill").args(["-KILL", &id]).status().unwrap();
            assert!(killed.success());
        });
        done.assert_sound();
        let summary = &done.outcome.summary;
        assert_eq!((summary.saved_valid, summary.accepted()), (1, 2));
    });
}

/// Case a of the second review of #41, for the recorder itself.
#[test]
fn a_mistake_in_the_session_leaves_a_fault_in_the_log_and_the_outputs_safe() {
    both(|base| {
        // Give the driver a second of buffering so a scheduling delay does
        // not cause frame loss before the deliberate panic.
        let setup = Setup {
            rate_hz: 10,
            pre: 2,
            post: 3,
            panic_at: Some("capture-complete"),
            ..base.clone()
        };
        let done = setup.run(|operator| {
            operator.wait_until_armed();
            operator.press();
        });
        assert!(done.board.is_safe());
        assert_eq!(done.leased_slots, 0);
        let fault = done.position("fault", |body| body.name() == "integrity-fault");
        let end = done.position("end", |body| body.name() == "shutdown-complete");
        assert!(fault < end);
        let problem = done.outcome.problem.unwrap();
        assert!(
            problem.message.contains("a synthetic mistake"),
            "auto_recovery={}: {}",
            base.auto_recovery,
            problem.message
        );
    });
}

#[test]
fn cameras_that_cannot_be_started_end_the_session_with_the_reason() {
    both(|base| {
        // An image without a pulse looks like the first one of this camera.
        let stray = Incident::StrayImage {
            camera: Camera1,
            after: Duration::from_millis(1),
        };
        let done = with(base, vec![stray]).run(|operator| {
            operator.wait_for("shutdown-requested");
        });
        done.assert_sound();
        assert_eq!(done.count("shutdown-requested"), 1);
        assert_eq!(done.outcome.summary.accepted(), 0);
        let problem = done.outcome.problem.unwrap();
        assert!(
            problem.message.contains("cannot be started"),
            "{}",
            problem.message
        );
    });
}

/// They come from a bad cable, but no image is lost and no recording depends on them.
#[test]
fn errors_that_only_the_camera_counts_are_told_and_spoil_nothing() {
    both(|base| {
        let done = with(
            base,
            vec![Incident::LinkErrors {
                camera: Camera2,
                per_pulse: 3,
            }],
        )
        .run(|operator| {
            operator.record();
            operator.stop(StopCause::CtrlC);
        });
        done.assert_sound();
        assert_eq!(done.outcome.problem, None);
        let [notice] = &done.outcome.notices[..] else {
            panic!("{:?}", done.outcome.notices);
        };
        assert!(notice.contains("SYN-2"), "{notice}");
        let details = done
            .report
            .incidents()
            .iter()
            .find(|incident| incident.description.contains("(SimulatedErrors)"))
            .expect("inspect reports the rise from the camera process");
        assert_eq!(details.event, "acquisition-stopped");
        assert_eq!(details.cameras, ["SYN-2"]);
        assert_eq!(done.report.outcome(), Outcome::Complete);
    });
}

/// Whatever goes wrong with one step of the hardware, the log and the files agree, no image is
/// wrong, and the outputs are off in the end.
fn assert_sound_after(base: &Setup, fault: &Fault, steps: &[Step]) {
    let limit = Duration::from_millis(900);
    for &step in steps {
        let setup = Setup {
            faults: vec![PlannedFault::new(step, fault.clone()).times(1)],
            camera_limits: CameraLimits {
                group: limit,
                stop: limit,
                acknowledgement: limit,
                close: limit,
                ..CameraLimits::default()
            },
            limits: Limits {
                final_counts: Duration::from_millis(600),
                ..Limits::default()
            },
            ..base.clone()
        };
        let done = setup.run(|operator| {
            let is_over = |body: &EventBody| {
                matches!(
                    body,
                    EventBody::ShutdownRequested(_) | EventBody::AcquisitionStopped(_)
                )
            };
            operator.wait_until("armed or the end", |body| match body {
                EventBody::Lifecycle(event) => event.state.as_str() == "armed",
                body => is_over(body),
            });
            operator.press();
            operator.wait_until("a result or the end", |body| {
                matches!(body, EventBody::WriterComplete(_)) || is_over(body)
            });
            operator.stop(StopCause::CtrlC);
        });
        done.assert_sound();
        if *fault == Fault::Hang {
            assert_eq!(done.count("shutdown-requested"), 1, "{step:?}");
            assert!(done.outcome.problem.is_some(), "{step:?}");
        }
    }
}

#[test]
fn a_failed_raise_keeps_its_times_before_the_successful_lowering() {
    let delay = Duration::from_millis(2);
    let raise = Step::RaiseAcknowledgement;
    let done = Setup {
        faults: vec![
            PlannedFault::new(raise, Fault::Slow(delay)),
            PlannedFault::new(raise, Fault::Fail("cannot raise".into())),
        ],
        ..Setup::default()
    }
    .run(|operator| {
        operator.record();
        operator.stop(StopCause::CtrlC);
    });
    done.assert_sound();
    assert_eq!(done.outcome.summary.saved_invalid, 1);
    let pulse = done
        .events
        .iter()
        .find_map(|event| match &event.body {
            EventBody::Acknowledgement(pulse) if pulse.phase == AcknowledgementPhase::Completed => {
                Some(pulse)
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(pulse.failure.as_deref(), Some("cannot raise"));
    assert!(!pulse.repeated_failure);
    let low_started = pulse.low_started_ns.unwrap();
    let low_completed = pulse.low_completed_ns.unwrap();
    assert!(pulse.high_started_ns.0 > 0);
    let elapsed = pulse
        .high_completed_ns
        .0
        .saturating_sub(pulse.high_started_ns.0);
    assert!(Duration::from_nanos(elapsed) >= delay);
    assert!(pulse.high_completed_ns <= low_started);
    assert!(low_started <= low_completed);

    let recording = Recording::open(done.outcome.recordings[0].as_ref()).unwrap();
    assert_eq!(recording.contents().valid(), Some(false));
    let trigger = &recording.contents().trigger.as_ref().unwrap().attributes;
    for (name, time) in [
        ("acknowledgement_high_started_ns", pulse.high_started_ns),
        ("acknowledgement_high_completed_ns", pulse.high_completed_ns),
        ("acknowledgement_low_started_ns", low_started),
        ("acknowledgement_low_completed_ns", low_completed),
    ] {
        assert_eq!(trigger.integer(name), Some(i128::from(time.0)), "{name}");
    }
}

#[test]
fn a_step_of_the_hardware_that_fails_leaves_a_sound_session() {
    both(|base| {
        let steps = [
            Step::RaiseAcknowledgement,
            Step::LowerAcknowledgement,
            Step::StopTriggers,
            Step::StopAcquisition,
            Step::ReadLostImages { camera: Camera2 },
            Step::Close,
        ];
        assert_sound_after(base, &Fault::Fail("synthetic refusal".into()), &steps);
    });
}

#[test]
fn a_step_of_the_hardware_that_hangs_leaves_a_sound_session() {
    both(|base| {
        let steps = [
            Step::RaiseAcknowledgement,
            Step::LowerAcknowledgement,
            Step::StopTriggers,
            Step::StopAcquisition,
            Step::ReadCounters,
            Step::ReadLostImages { camera: Camera2 },
            Step::Close,
        ];
        assert_sound_after(base, &Fault::Hang, &steps);
    });
}
