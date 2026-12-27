//! Sessions in which nothing goes wrong.

use std::time::Duration;

use cam_recorder_camera_simulation::{Fault, PlannedFault, Step};
use cam_recorder_events::{Decision, Event, EventBody, RejectionReason, RequestSource};
use cam_recorder_model::CameraName;
use cam_recorder_requests::StopCause;
use cam_recorder_run_report::Outcome;
use cam_recorder_session::PlanError;

use crate::rig::{Done, Setup};

fn rejections(done: &Done) -> Vec<RejectionReason> {
    let requests = done.events.iter().filter_map(|event| match &event.body {
        EventBody::Request(request) => Some(&request.decision),
        _ => None,
    });
    let reasons = requests.filter_map(|decision| match decision {
        Decision::Rejected { reason, .. } => Some(reason.clone()),
        Decision::Accepted { .. } => None,
    });
    reasons.collect()
}

#[test]
fn a_normal_session_is_complete() {
    let done = Setup::default().run(|operator| {
        operator.record();
        operator.wait_for("publication-continuity");
        operator.press();
        operator.wait_for("writer-complete");
        operator.stop(StopCause::CtrlC);
    });
    done.assert_sound();
    assert_eq!(done.outcome.problem, None);
    assert_eq!(done.outcome.notices, [""; 0]);
    assert_eq!(done.outcome.summary.saved_valid, 2);
    assert_eq!(
        done.report.outcome(),
        Outcome::Complete,
        "{}",
        done.report.text()
    );
    // A pause can only be judged if it is measured. The pulses come every 5 ms.
    let pause = done.outcome.pauses.between_groups;
    assert!(
        pause >= Duration::from_millis(4) && pause < Duration::from_secs(1),
        "{pause:?}"
    );
    for recording in 0..2 {
        for ids in done.frame_ids(recording).values() {
            assert_eq!(ids.len(), 15);
        }
    }
}

/// Acceptance case 1 of #16.
#[test]
fn the_acknowledgement_rises_only_after_the_boundary_is_committed_and_for_no_refused_request() {
    let done = Setup::default().run(|operator| {
        // Too early.
        operator.press();
        operator.wait_for("request");
        operator.wait_until_armed();
        operator.press();
        // While the images after the trigger come.
        operator.wait_for("request");
        operator.press();
        operator.wait_for("request");
        operator.wait_for("writer-complete");
        operator.stop(StopCause::CtrlC);
    });
    done.assert_sound();
    let expected = [RejectionReason::NotArmed, RejectionReason::CapturingPost];
    assert_eq!(rejections(&done), expected);
    let raised = format!("begin {:?}", Step::RaiseAcknowledgement);
    let raised = done.board.log.iter().filter(|line| **line == raised);
    assert_eq!(raised.count(), 1);
    let accepted = done.events.iter().find_map(|event| match &event.body {
        EventBody::Request(request) => match request.decision {
            Decision::Accepted {
                boundary_committed_ns,
                ..
            } => Some((
                event.monotonic_ns,
                request.detected_ns,
                boundary_committed_ns,
            )),
            Decision::Rejected { .. } => None,
        },
        _ => None,
    });
    let (logged, detected, committed) = accepted.unwrap();
    let high = done.events.iter().find_map(|event| match &event.body {
        EventBody::Acknowledgement(event) => Some(event.high_started_ns),
        _ => None,
    });
    assert!(detected <= committed && committed <= logged && logged <= high.unwrap());
}

/// Acceptance case 2 of #16.
#[test]
fn a_request_at_capacity_is_refused_and_accepted_again_once_a_slot_is_free() {
    let setup = Setup {
        capacity: 1,
        ..Setup::default()
    };
    let done = setup.run(|operator| {
        operator.wait_until_armed();
        operator.press();
        operator.wait_for("writer-start");
        operator.press();
        operator.wait_for("request");
        operator.wait_for("capacity-released");
        operator.wait_until_armed();
        operator.press();
        operator.wait_for("writer-complete");
        operator.stop(StopCause::CtrlC);
    });
    done.assert_sound();
    assert_eq!(rejections(&done), [RejectionReason::WriterBusy]);
    assert_eq!(done.outcome.summary.saved_valid, 2);
}

/// Case f of the second review of #41.
#[test]
fn an_input_that_is_not_enabled_asks_for_nothing() {
    let setup = Setup {
        keyboard: false,
        front: false,
        front_input: vec![(Duration::from_millis(300), true)],
        ..Setup::default()
    };
    let done = setup.run(|operator| {
        operator.wait_until_armed();
        operator.press();
        std::thread::sleep(Duration::from_millis(700));
        operator.stop(StopCause::Sigterm);
    });
    done.assert_sound();
    assert_eq!(done.count("request"), 0);
    assert_eq!(done.count("trigger-eligibility"), 0);
    assert_eq!(done.outcome.problem, None);
}

#[test]
fn the_front_input_makes_a_recording_for_each_edge() {
    let at = Duration::from_millis;
    let setup = Setup {
        keyboard: false,
        front: true,
        front_input: vec![(at(400), true), (at(450), false), (at(800), true)],
        ..Setup::default()
    };
    let done = setup.run(|operator| {
        operator.wait_for("writer-complete");
        operator.wait_for("writer-complete");
        operator.stop(StopCause::CtrlC);
    });
    done.assert_sound();
    assert_eq!(done.outcome.summary.saved_valid, 2);
    let is_front = |event: &&Event| {
        matches!(&event.body, EventBody::Request(request)
            if request.source == RequestSource::FrontGpi0
                && request.configured_input == "rising-edge")
    };
    assert_eq!(done.events.iter().filter(is_front).count(), 2);
}

/// Only the last reading of the counters proves this recording.
#[test]
fn slow_counters_at_the_stop_do_not_cost_a_recording() {
    stop_with_slow_counters(false);
}

#[test]
fn a_periodic_reading_during_the_stop_leaves_time_for_the_final_counters() {
    stop_with_slow_counters(true);
}

fn stop_with_slow_counters(during_periodic_reading: bool) {
    let slow = Fault::Slow(Duration::from_millis(800));
    let done = Setup {
        // The first report has both cameras.
        faults: vec![PlannedFault::new(Step::ReadCounters, slow).after(2)],
        ..Setup::default()
    }
    .run(move |operator| {
        operator.wait_until_armed();
        if during_periodic_reading {
            // With two cameras the first periodic report takes 1.6 s. The next is
            // already due when it arrives, so it starts just before this recording.
            operator.wait_for("integrity-counters");
        }
        operator.press();
        operator.wait_for("acknowledgement");
        operator.stop(StopCause::CtrlC);
    });
    done.assert_sound();
    assert_eq!(done.outcome.problem, None);
    assert_eq!(done.outcome.summary.saved_valid, 1);
    if during_periodic_reading {
        // The baseline, both periodic reports and the final one.
        assert_eq!(done.count("integrity-counters"), 4);
    }
}

#[test]
fn requests_without_end_cannot_hold_up_a_stop() {
    let done = Setup::default().run(|operator| {
        operator.wait_until_armed();
        operator.stop(StopCause::CtrlC);
        operator.press_until("acquisition-stopped");
    });
    assert_eq!(done.outcome.problem, None);
}

/// Two equal cameras report the same, so only their names tell that the images of each one
/// would be stored under the hardware ID of the other.
#[test]
fn cameras_that_were_exchanged_since_they_were_opened_are_refused() {
    let refusal = Setup {
        is_equal: true,
        ..Setup::default()
    }
    .refusal(|text| {
        let text = text.replace("SYN-1", "SYN-X").replace("SYN-2", "SYN-1");
        text.replace("SYN-X", "SYN-2")
    });
    assert!(
        matches!(
            &refusal,
            PlanError::OtherHardware {
                camera: CameraName::Camera1,
                ..
            }
        ),
        "{refusal}"
    );
}

#[test]
fn the_plan_must_agree_with_the_trigger_output_set_at_open() {
    let refusal = Setup::default().refusal(|text| {
        text.replace(
            "[hardware]",
            "[hardware]\nframe_trigger_output_enabled = true",
        )
    });
    assert!(matches!(refusal, PlanError::ChangedHardware), "{refusal}");
}
