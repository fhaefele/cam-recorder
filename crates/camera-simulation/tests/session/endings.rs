//! How a session ends, and what becomes of the recordings that were accepted before.

use std::{fs, time::Duration};

use cam_recorder_camera_simulation::{Fault, PlannedFault, Step};
use cam_recorder_events::{AcknowledgementPhase, ErrorType, EventBody, StopReason};
use cam_recorder_requests::{Input, StopCause};
use cam_recorder_session::Limits;

use crate::rig::Setup;

/// Acceptance case 3 of #16 without the terminal, and case e of the second review of #41.
#[test]
fn every_reason_to_stop_finishes_the_open_recording_and_is_logged_as_itself() {
    let causes = [
        (StopCause::CtrlC, StopReason::CtrlC),
        (StopCause::Sigterm, StopReason::Sigterm),
        (StopCause::Sighup, StopReason::Sighup),
        (StopCause::TerminalClosed, StopReason::TerminalClosed),
    ];
    for (cause, reason) in causes {
        // Ten driver buffers cover a second of scheduling delay at 10 Hz.
        // Keep three post-trigger frames so the stop can arrive during capture
        // even if the first frame arrives immediately.
        let setup = Setup {
            rate_hz: 10,
            pre: 2,
            post: 3,
            ..Setup::default()
        };
        let done = setup.run(move |operator| {
            operator.wait_until_armed();
            operator.press();
            operator.wait_for("request");
            operator.stop(cause);
            // Another one changes nothing.
            operator.stop(StopCause::CtrlC);
        });
        done.assert_sound();
        assert_eq!(
            done.outcome.summary.saved_valid,
            1,
            "{cause:?}, summary={:?}, problem={:?}",
            done.outcome.summary,
            done.outcome.problem.as_ref().map(|problem| &problem.kind)
        );
        assert_eq!(done.outcome.problem, None);
        let reasons = done.events.iter().filter_map(|event| match &event.body {
            EventBody::ShutdownRequested(event) => Some(event.reason.clone()),
            _ => None,
        });
        assert_eq!(reasons.collect::<Vec<_>>(), [reason]);
        let stop = done.position("stop", |body| body.name() == "shutdown-requested");
        let complete = done.position("capture", |body| body.name() == "capture-complete");
        assert!(stop < complete);
    }
}

#[test]
fn a_stop_preserves_the_full_acknowledgement_even_when_the_raise_is_slow() {
    let delay = Duration::from_millis(50);
    let setup = Setup {
        post: 1,
        pulse_ms: 100,
        faults: vec![PlannedFault::new(
            Step::RaiseAcknowledgement,
            Fault::Slow(delay),
        )],
        ..Setup::default()
    };
    let length = Duration::from_millis(setup.pulse_ms.into());
    let done = setup.run(|operator| {
        operator.wait_until_armed();
        operator.press();
        operator.wait_for("request");
        operator.stop(StopCause::CtrlC);
    });
    done.assert_sound();
    assert_eq!(done.outcome.problem, None);
    assert_eq!(done.outcome.summary.saved_valid, 1);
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
    assert_eq!(pulse.failure, None);
    let raised = pulse.high_completed_ns.0;
    assert!(Duration::from_nanos(raised - pulse.high_started_ns.0) >= delay);
    assert!(Duration::from_nanos(pulse.low_started_ns.unwrap().0 - raised) >= length);
}

#[test]
fn a_stop_during_a_slow_start_ends_the_session_without_a_recording() {
    let slow = Fault::Slow(Duration::from_millis(800));
    for step in [Step::StartAcquisition, Step::StartTriggers] {
        let setup = Setup {
            faults: vec![PlannedFault::new(step, slow.clone())],
            ..Setup::default()
        };
        let done = setup.run(|operator| {
            operator.wait_for("lifecycle");
            operator.press();
            operator.stop(StopCause::CtrlC);
        });
        done.assert_sound();
        assert_eq!(done.outcome.problem, None);
        assert_eq!(done.outcome.summary.rejected, 1);
        assert_eq!(done.count("integrity-fault"), 0, "{}", done.log());
    }
}

/// Acceptance case 4 of #16.
#[test]
fn a_failing_writer_affects_only_its_own_recording_and_the_summary_shows_it() {
    let done = Setup::default().run(|operator| {
        operator.wait_until_armed();
        operator.press();
        operator.wait_for("writer-start");
        operator.wait_until_armed();
        operator.press();
        let request = operator.wait_for("request");
        let EventBody::Request(request) = request.body else {
            unreachable!();
        };
        let cam_recorder_events::Decision::Accepted { segment, .. } = request.decision else {
            panic!("{request:?}");
        };
        // Somebody takes the temporary name before the writer does.
        let path = segment.event_id.as_str().replace(".h5", ".incomplete.h5");
        fs::write(path, "something else").unwrap();
        // Without a stop: the failure ends the session.
    });
    let summary = &done.outcome.summary;
    assert_eq!((summary.saved_valid, summary.publication_failures), (1, 1));
    let is_stop = |body: &EventBody| {
        matches!(body, EventBody::ShutdownRequested(event)
            if event.reason == StopReason::WriterFailure)
    };
    let failure = done.position("failure", |body| body.name() == "writer-failure");
    assert!(failure < done.position("stop", is_stop));
    crate::rig::assert_images(done.outcome.recordings[0].as_ref());
    assert_eq!(done.leased_slots, 0);
    assert!(done.board.is_safe());
}

/// Case b of the second review of #41.
#[test]
fn a_run_directory_that_was_moved_fails_the_session_and_tells_the_new_place() {
    let done = Setup::default().run(|operator| {
        operator.record();
        let moved = operator.directory.with_file_name("moved");
        fs::rename(&operator.directory, moved).unwrap();
        operator.stop(StopCause::CtrlC);
    });
    let problem = done.outcome.problem.unwrap();
    assert!(problem.message.contains("/moved"), "{}", problem.message);
    let is_failure = |body: &EventBody| matches!(body, EventBody::Failure(event) if event.message == problem.message);
    let last = done.events.len() - 1;
    let failure = done.events.iter().position(|event| is_failure(&event.body));
    assert_eq!(failure, Some(last - 1));
}

/// A part of case d of the second review of #41.
#[test]
fn writers_that_do_not_finish_in_time_end_the_session_with_the_names_of_their_files() {
    let setup = Setup {
        limits: Limits {
            writers: Duration::ZERO,
            written_bytes_per_second: u64::MAX,
            ..Limits::default()
        },
        ..Setup::default()
    };
    let done = setup.run(|operator| {
        operator.wait_until_armed();
        operator.press();
        operator.wait_for("request");
        operator.stop(StopCause::CtrlC);
    });
    assert_eq!(done.outcome.summary.publication_failures, 1);
    let [unfinished] = &done.outcome.unfinished[..] else {
        panic!("{:?}", done.outcome);
    };
    let problem = done.outcome.problem.as_ref().unwrap();
    assert!(problem.message.contains(unfinished.as_str()));
    let EventBody::ShutdownComplete(end) = &done.events.last().unwrap().body else {
        panic!("{}", done.log());
    };
    assert_eq!(end.stopped.outstanding_segments, 1);
}

#[test]
fn an_input_that_fails_finishes_the_open_recording_and_fails_the_session() {
    let done = Setup::default().run(|operator| {
        operator.wait_until_armed();
        operator.press();
        operator.wait_for("request");
        operator.send(Input::Failed(std::io::Error::other("synthetic")));
    });
    done.assert_sound();
    assert_eq!(done.outcome.summary.saved_valid, 1);
    assert!(done.outcome.problem.unwrap().message.contains("synthetic"));
}

/// Nothing in the log can tell this, so only the outcome does.
#[test]
fn a_log_that_is_full_at_its_last_event_is_a_problem_of_the_session() {
    let setup = Setup {
        log_full_at: Some("shutdown-complete"),
        ..Setup::default()
    };
    let done = setup.run(|operator| {
        operator.record();
        operator.stop(StopCause::CtrlC);
    });
    assert_eq!(done.outcome.summary.saved_valid, 1);
    let problem = done.outcome.problem.as_ref().unwrap();
    assert_eq!(problem.kind, ErrorType::Io);
    assert!(problem.message.contains("a synthetic full disk"));
}

#[test]
fn a_request_that_the_log_refuses_never_raises_the_output() {
    let setup = Setup {
        log_full_at: Some("request"),
        ..Setup::default()
    };
    let done = setup.run(|operator| {
        operator.wait_until_armed();
        operator.press();
    });
    assert!(!done.board.has_begun(Step::RaiseAcknowledgement));
    assert!(done.board.is_safe());
    assert_eq!(done.outcome.problem.unwrap().kind, ErrorType::Io);
    assert_eq!(done.outcome.summary.saved_valid, 0);
    assert_eq!(done.leased_slots, 0);
}
