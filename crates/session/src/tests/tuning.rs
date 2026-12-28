//! Exercise the session gate, real writers and independent log reader together.

use cam_recorder_events::{
    AcknowledgementPhase, Decision, DrainReason, EventBody, LifecycleState, RejectionReason,
    RequestGate,
};
use cam_recorder_model::CameraName;
use cam_recorder_run_report::Outcome;

use crate::RestartPurpose;

use super::{
    bench::{Command::*, DiskTurn, Done, Story, play, pulses},
    camera::Trouble,
};

fn order(done: &Done, names: &[&str]) {
    let mut events = done.events.iter();
    for &name in names {
        assert!(
            events.any(|event| event.body.name() == name),
            "missing {name}\n{}",
            done.log()
        );
    }
}

fn rejected(done: &Done) -> Vec<RejectionReason> {
    done.events
        .iter()
        .filter_map(|event| {
            let EventBody::Request(request) = &event.body else {
                return None;
            };
            match &request.decision {
                Decision::Rejected { reason, .. } => Some(reason.clone()),
                Decision::Accepted { .. } => None,
            }
        })
        .collect()
}

fn no_open_gate_after_unlock(done: &Done) {
    let mut unlocked = false;
    for event in &done.events {
        match &event.body {
            EventBody::TuningUnlocked(_) => unlocked = true,
            EventBody::TuningLocked(_) => unlocked = false,
            EventBody::Lifecycle(state) if unlocked => {
                assert_ne!(state.state, LifecycleState::Armed);
                assert_ne!(state.request_gate, Some(RequestGate::Open));
            }
            EventBody::TriggerEligibility(input) if unlocked => assert!(!input.eligible),
            EventBody::RecoveryComplete(complete) => {
                assert!(!complete.trigger_gate_open && !complete.trigger_eligible);
            }
            _ => {}
        }
    }
}

#[test]
fn unlock_rejects_an_undecided_ticket_and_releases_even_a_late_name() {
    for late in [false, true] {
        let done = play(&Story {
            requests_ms: vec![400, 500],
            tuning: vec![(410, Unlock), (420, ExpectUnlocked)],
            troubles: vec![Trouble::NoBoundary],
            disk: vec![DiskTurn {
                after_ms: if late { 50 } else { 1 },
                ..DiskTurn::PROMPT
            }],
            ..Story::default()
        });
        assert_eq!(done.outcome.problem, None, "{}", done.log());
        assert_eq!(done.names_released, 1);
        assert_eq!(done.count("acknowledgement"), 0);
        assert_eq!(
            rejected(&done),
            [RejectionReason::Tuning, RejectionReason::Tuning]
        );
        order(
            &done,
            &[
                "request",
                "tuning-unlocked",
                "request",
                "shutdown-requested",
            ],
        );
        no_open_gate_after_unlock(&done);
    }
}

#[test]
fn controller_has_the_last_word_even_after_the_file_was_reserved() {
    let done = play(&Story {
        requests_ms: vec![400],
        tuning: vec![(410, RefuseCommit)],
        disk: vec![DiskTurn {
            after_ms: 20,
            ..DiskTurn::PROMPT
        }],
        ..Story::default()
    });
    assert_eq!(done.names_released, 1);
    assert_eq!(rejected(&done), [RejectionReason::Tuning]);
    assert_eq!(done.count("acknowledgement"), 0);
}

#[test]
fn unlock_finishes_the_post_window_acknowledgement_and_durable_publication() {
    let done = play(&Story {
        requests_ms: vec![400, 520],
        tuning: vec![
            (416, Unlock),
            (450, ExpectDraining),
            (620, ExpectDraining),
            (960, ExpectUnlocked),
        ],
        post: 15,
        acknowledgement_ms: 100,
        disk: vec![
            DiskTurn::PROMPT,
            DiskTurn {
                before_ms: 220,
                ..DiskTurn::PROMPT
            },
            DiskTurn::PROMPT,
        ],
        ..Story::default()
    });
    assert_eq!(done.outcome.problem, None, "{}", done.log());
    assert_eq!(done.outcome.summary.saved_valid, 1);
    let first = &done.accepted[0];
    let (valid, frames) = pulses(first.path.as_ref(), first);
    assert_eq!(valid, Some(true));
    for camera in frames {
        assert_eq!(
            camera,
            (first.boundary - 2..=first.boundary + 15).collect::<Vec<_>>()
        );
    }
    assert_eq!(rejected(&done), [RejectionReason::Tuning]);
    order(
        &done,
        &[
            "writer-complete",
            "capacity-released",
            "publication-drained",
            "tuning-unlocked",
            "shutdown-requested",
        ],
    );
    let mut events = done.events.iter();
    assert!(events.any(|event| matches!(&event.body, EventBody::Lifecycle(state)
        if state.state == LifecycleState::TuningDraining && state.request_gate == Some(RequestGate::Closed))));
    assert!(events.any(
        |event| matches!(&event.body, EventBody::Acknowledgement(ack)
        if ack.phase == AcknowledgementPhase::Completed && ack.failure.is_none())
    ));
    assert!(events.any(
        |event| matches!(&event.body, EventBody::PublicationDrained(end)
        if end.reason == DrainReason::Tuning && !end.rearm_expected)
    ));
    no_open_gate_after_unlock(&done);
    assert_eq!(
        done.report.outcome(),
        Outcome::Complete,
        "{}",
        done.report.text()
    );
}

#[test]
fn recovery_before_or_after_unlock_never_opens_admission() {
    for unlock in [450, 730] {
        let done = play(&Story {
            requests_ms: vec![300, 1030],
            tuning: vec![(unlock, Unlock), (1100, ExpectUnlocked)],
            stop_ms: 1300,
            troubles: vec![Trouble::Lose {
                camera: 1,
                pulse: 130,
            }],
            replacements: vec![vec![]],
            ..Story::default()
        });
        assert_eq!(done.outcome.problem, None, "{}", done.log());
        assert_eq!(done.count("recovery-complete"), 1);
        assert_eq!(done.count("tuning-unlocked"), 1);
        assert_eq!(rejected(&done), [RejectionReason::Tuning]);
        no_open_gate_after_unlock(&done);
        assert_eq!(
            done.report.outcome(),
            Outcome::Explained,
            "{}",
            done.report.text()
        );
    }
}

#[test]
fn a_tuning_drain_waits_for_a_writer_from_before_recovery() {
    let done = play(&Story {
        requests_ms: vec![300, 1100],
        tuning: vec![
            (490, Unlock),
            (1000, ExpectDraining),
            (1430, ExpectUnlocked),
        ],
        stop_ms: 1550,
        troubles: vec![Trouble::Lose {
            camera: 1,
            pulse: 130,
        }],
        replacements: vec![vec![]],
        disk: vec![
            DiskTurn::PROMPT,
            DiskTurn {
                before_ms: 800,
                ..DiskTurn::PROMPT
            },
            DiskTurn::PROMPT,
        ],
        ..Story::default()
    });
    assert_eq!(done.outcome.problem, None, "{}", done.log());
    order(
        &done,
        &[
            "recovery-complete",
            "writer-complete",
            "capacity-released",
            "tuning-unlocked",
        ],
    );
    assert_eq!(rejected(&done), [RejectionReason::Tuning]);
    no_open_gate_after_unlock(&done);
    assert_eq!(
        done.report.outcome(),
        Outcome::Explained,
        "{}",
        done.report.text()
    );
}

#[test]
fn initial_arming_is_the_same_with_and_without_the_settings_controller() {
    for busy_ms in [0, 500] {
        for tuning in [vec![], vec![(900, Unlock)]] {
            let done = play(&Story {
                front: true,
                busy_ms,
                report_every_us: 650_000,
                requests_ms: vec![55, 400],
                tuning,
                ..Story::default()
            });
            assert_eq!(done.outcome.problem, None, "{}", done.log());
            assert_eq!(rejected(&done), [RejectionReason::NotArmed]);
            assert_eq!(done.outcome.summary.saved_valid, 1);
            order(
                &done,
                &[
                    "request",
                    "request",
                    "integrity-counters",
                    "writer-complete",
                ],
            );
            assert_eq!(
                done.report.outcome(),
                Outcome::Complete,
                "{}",
                done.report.text()
            );
        }
    }
}

#[test]
fn locking_reports_when_only_the_first_front_input_sample_is_missing() {
    // At 200 Hz history fills in about 110 ms. Only a restart needs
    // the counter report at 300 ms. The first input arrives at 500 ms.
    let done = play(&Story {
        front: true,
        troubles: vec![Trouble::NoInput {
            ms: 0,
            until_ms: 500,
        }],
        report_every_us: 300_000,
        tuning: vec![
            (50, ExpectWaitingForInput(false)),
            (220, ExpectWaitingForInput(true)),
            (560, ExpectWaitingForInput(false)),
            (600, Unlock),
            (700, Lock),
            (920, ExpectWaitingForInput(false)),
            (1100, ExpectWaitingForInput(true)),
            (1320, ExpectWaitingForInput(false)),
        ],
        requests_ms: vec![250, 1100, 1350],
        stop_ms: 1800,
        ..Story::default()
    });
    assert_eq!(done.outcome.problem, None, "{}", done.log());
    assert_eq!(done.count("tuning-locked"), 1);
    assert_eq!(
        rejected(&done),
        [RejectionReason::NotArmed, RejectionReason::Tuning]
    );
    assert_eq!(done.outcome.summary.saved_valid, 1);
}

#[test]
fn lock_on_the_same_process_requires_new_history_and_discards_old_input() {
    for pre in [0, 3] {
        let done = play(&Story {
            pre,
            front: true,
            requests_ms: vec![55, 550, 630, 850, 1510],
            keys_ms: vec![0, 0, 170, 0, 0],
            tuning: vec![(400, Unlock), (500, Lock), (1120, Unlock), (1180, Lock)],
            stop_ms: 1800,
            ..Story::default()
        });
        assert_eq!(done.outcome.problem, None, "{}", done.log());
        assert_eq!(done.starts, 3);
        assert_eq!(done.count("tuning-locked"), 2);
        assert_eq!(done.count("recovery-history-ready"), 0);
        assert_eq!(
            rejected(&done),
            [
                RejectionReason::NotArmed,
                RejectionReason::Tuning,
                RejectionReason::NotArmed
            ]
        );
        assert_eq!(done.outcome.summary.saved_valid, 2);
        order(
            &done,
            &[
                "tuning-unlocked",
                "acquisition-stopped",
                "tuning-restarting",
                "startup",
                "hardware-configuration",
                "acknowledgement-startup",
                "tuning-locked",
                "trigger-eligibility",
            ],
        );
        assert_eq!(done.accepted[0].acquisition, 2);
        assert_eq!(done.accepted[1].acquisition, 3);
        no_open_gate_after_unlock(&done);
        assert_eq!(
            done.report.outcome(),
            Outcome::Complete,
            "{}",
            done.report.text()
        );
    }
}

#[test]
fn unlocking_during_lock_cancels_the_intent_without_a_duplicate_unlock() {
    let done = play(&Story {
        requests_ms: vec![850],
        tuning: vec![
            (400, Unlock),
            (500, Lock),
            (560, Unlock),
            (720, ExpectUnlocked),
        ],
        ..Story::default()
    });
    assert_eq!(done.count("tuning-unlocked"), 1);
    assert_eq!(done.count("tuning-locked"), 0);
    assert_eq!(rejected(&done), [RejectionReason::Tuning]);
    no_open_gate_after_unlock(&done);
    assert_eq!(
        done.report.outcome(),
        Outcome::Complete,
        "{}",
        done.report.text()
    );
}

#[test]
fn recovery_during_lock_requires_another_explicit_lock() {
    let done = play(&Story {
        requests_ms: vec![720, 1200],
        tuning: vec![(45, Unlock), (90, Lock), (690, ExpectUnlocked), (820, Lock)],
        troubles: vec![Trouble::Lose {
            camera: 1,
            pulse: 30,
        }],
        replacements: vec![vec![]],
        stop_ms: 1450,
        ..Story::default()
    });
    assert_eq!(done.outcome.problem, None, "{}", done.log());
    assert_eq!(done.count("tuning-unlocked"), 1);
    assert_eq!(done.count("tuning-locked"), 1);
    order(
        &done,
        &[
            "tuning-unlocked",
            "tuning-restarting",
            "recovery-complete",
            "tuning-restarting",
            "tuning-locked",
        ],
    );
    assert_eq!(rejected(&done), [RejectionReason::Tuning]);
    assert_eq!(done.outcome.summary.saved_valid, 1);
    no_open_gate_after_unlock(&done);
    assert_eq!(
        done.report.outcome(),
        Outcome::Explained,
        "{}",
        done.report.text()
    );
}

#[test]
fn a_contradiction_in_the_final_counts_overrides_a_planned_restart() {
    for command in [
        Replace(RestartPurpose::Apply),
        Replace(RestartPurpose::Preview(CameraName::Camera1)),
        Lock,
    ] {
        let done = play(&Story {
            tuning: vec![(300, Unlock), (350, command), (780, ExpectUnlocked)],
            requests_ms: vec![810],
            troubles: vec![Trouble::ImageUncounted],
            replacements: vec![vec![]],
            ..Story::default()
        });
        assert_eq!(done.count("tuning-restarting"), 0);
        assert_eq!(done.count("recovery-complete"), 1, "{}", done.log());
        assert_eq!(rejected(&done), [RejectionReason::Tuning]);
        no_open_gate_after_unlock(&done);
        assert_eq!(
            done.report.outcome(),
            Outcome::Explained,
            "{}",
            done.report.text()
        );
    }
}

#[test]
fn stop_during_lock_never_rearms_or_starts_a_second_replacement() {
    for stop_ms in [500, 575] {
        let done = play(&Story {
            tuning: vec![(300, Unlock), (500, Lock)],
            stop_ms,
            ..Story::default()
        });
        assert_eq!(done.count("tuning-locked"), 0);
        assert_eq!(done.count("shutdown-complete"), 1);
        assert_eq!(done.count("recovery-started"), 0);
        assert_eq!(done.outcome.problem, None, "{}", done.log());
        no_open_gate_after_unlock(&done);
        assert_eq!(
            done.report.outcome(),
            Outcome::Complete,
            "{}",
            done.report.text()
        );
    }
}

#[test]
fn missing_final_counts_require_recovery_without_refuting_a_verified_file() {
    for command in [
        Replace(RestartPurpose::Apply),
        Replace(RestartPurpose::Preview(CameraName::Camera1)),
        Lock,
    ] {
        for trouble in [Trouble::ImageInTransit, Trouble::NoFinalPulseCount] {
            let done = play(&Story {
                tuning: vec![(650, Unlock), (690, command), (1130, ExpectUnlocked)],
                requests_ms: vec![300, 1190],
                stop_ms: 1360,
                troubles: vec![trouble],
                replacements: vec![vec![]],
                ..Story::default()
            });
            assert_eq!(done.outcome.problem, None, "{}", done.log());
            assert_eq!(done.count("tuning-restarting"), 0);
            assert_eq!(done.outcome.summary.saved_valid, 1);
            order(
                &done,
                &[
                    "writer-complete",
                    "tuning-unlocked",
                    "recovery-started",
                    "recovery-complete",
                ],
            );
            assert_eq!(rejected(&done), [RejectionReason::Tuning]);
            no_open_gate_after_unlock(&done);
            assert_eq!(
                done.report.outcome(),
                Outcome::Explained,
                "{}",
                done.report.text()
            );
        }
    }
}

#[test]
fn refused_lock_has_no_new_startup_even_when_readings_arrived() {
    let done = play(&Story {
        tuning: vec![(300, Unlock), (500, Lock)],
        troubles: vec![Trouble::RefuseSecondStart],
        ..Story::default()
    });
    assert!(done.outcome.problem.is_some());
    assert_eq!(done.starts, 2);
    assert_eq!(done.count("startup"), 1);
    assert_eq!(done.count("tuning-locked"), 0);
    order(
        &done,
        &[
            "tuning-restarting",
            "tuning-operation-failed",
            "shutdown-complete",
        ],
    );
    no_open_gate_after_unlock(&done);
}

#[test]
fn a_stop_while_the_inbox_is_busy_prevents_the_next_lock_start() {
    let done = play(&Story {
        tuning: vec![(300, Unlock), (510, Lock)],
        busy_ms: 100,
        stop_ms: 580,
        ..Story::default()
    });
    assert_eq!(done.starts, 1, "{}", done.log());
    assert_eq!(done.count("tuning-restarting"), 0);
    assert_eq!(done.count("startup"), 1);
    assert_eq!(done.count("tuning-locked"), 0);
    no_open_gate_after_unlock(&done);
}

#[test]
fn the_front_input_can_run_while_lock_waits_for_a_slow_start() {
    let done = play(&Story {
        tuning: vec![(300, Unlock), (500, Lock)],
        front: true,
        troubles: vec![Trouble::SlowSecondStart],
        stop_ms: 1600,
        ..Story::default()
    });
    assert_eq!(done.outcome.problem, None, "{}", done.log());
    assert_eq!(done.count("startup"), 2);
    assert_eq!(done.count("tuning-locked"), 1);
    assert_eq!(
        done.report.outcome(),
        Outcome::Complete,
        "{}",
        done.report.text()
    );
}
