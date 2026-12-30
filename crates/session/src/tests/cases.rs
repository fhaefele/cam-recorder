//! Single cases that depend on the order of events.

use std::path::Path;

use cam_recorder_events::{Decision, ErrorType, EventBody, Outcome, RejectionReason};
use cam_recorder_run_report::{Outcome as RunOutcome, RequestState};

use super::{
    bench::{DiskTurn, Done, Fate, LIMIT_MS, Story, opened, play, play_with_inputs, settings},
    camera::{MS, Trouble},
    random::check,
};
use crate::plan::{Cameras, PlanError, Revision};

fn rejections(done: &Done) -> Vec<RejectionReason> {
    let decisions = done.events.iter().filter_map(|event| match &event.body {
        EventBody::Request(request) => Some(&request.decision),
        _ => None,
    });
    let reasons = decisions.filter_map(|decision| match decision {
        Decision::Rejected { reason, .. } => Some(reason.clone()),
        Decision::Accepted { .. } => None,
    });
    reasons.collect()
}

fn time_of(done: &Done, name: &str) -> u64 {
    let mut events = done.events.iter();
    let event = events.find(|event| event.body.name() == name);
    event
        .unwrap_or_else(|| panic!("no {name}\n{}", done.log()))
        .monotonic_ns
        .0
}

/// The capture is too short for the running comparison, so the counts of the end show it.
#[test]
fn half_the_rate_is_found_after_3_and_after_7_pulses() {
    for pulses in [3, 7] {
        let done = play(&Story {
            stop_ms: 12 + 5 * (pulses - 1) + 2,
            troubles: [0, 1]
                .map(|camera| Trouble::HalfRate { camera, pulse: 2 })
                .into(),
            ..Story::default()
        });
        let problem = done.outcome.problem.as_ref().unwrap();
        let advice = "Use a shorter exposure or a lower rate.";
        assert!(problem.message.contains(advice), "{}", problem.message);
        assert_eq!(done.report.outcome(), RunOutcome::Explained);
    }
}

#[test]
fn counts_that_are_not_final_before_the_first_pulse_cost_one_more_start() {
    let story = |starts| Story {
        requests_ms: vec![900],
        stop_ms: 1200,
        troubles: vec![Trouble::UnsettledStart { starts }],
        ..Story::default()
    };
    let done = play(&story(1));
    assert_eq!(done.outcome.problem, None);
    assert_eq!(done.outcome.summary.saved_valid, 1, "{}", done.log());
    assert_eq!(done.outcome.notices.len(), 1);
    assert_eq!(done.report.outcome(), RunOutcome::Complete);

    let done = play(&story(2));
    assert!(done.outcome.problem.is_some());
    assert_eq!(done.outcome.summary.accepted(), 0);

    // A stop can cancel startup before the generator runs, or arrive on the
    // same turn as a failed baseline and prevent the retry.
    for (starts, stop_ms) in [(0, 5), (1, 1), (1, 5), (1, 12)] {
        for replacements in [vec![], vec![vec![]]] {
            let done = play_with_inputs(
                &Story {
                    stop_ms,
                    replacements,
                    ..story(starts)
                },
                true,
            );
            assert_eq!(done.starts, 1);
            assert_eq!(done.report.outcome(), RunOutcome::Explained);
            assert_eq!(done.outcome.problem, None);
            assert!(done.outcome.notices.is_empty());
            assert_eq!(done.count("notice"), 0);
            assert_eq!(done.outcome.summary.accepted(), 0);
        }
    }
}

#[test]
fn a_pending_filename_closes_eligibility_until_the_request_expires() {
    let done = play(&Story {
        requests_ms: vec![400, 500],
        boundary_timeout_ms: 300,
        disk_hangs_ms: Some(300),
        stop_ms: 1000,
        ..Story::default()
    });
    assert_eq!(
        rejections(&done),
        [
            RejectionReason::BoundaryProcessing,
            RejectionReason::FilenameUnavailable,
        ]
    );
    let changes = done.events.iter().filter_map(|event| match &event.body {
        EventBody::TriggerEligibility(state) => Some(if state.eligible { "ready" } else { "busy" }),
        EventBody::Request(_) => Some("refused"),
        _ => None,
    });
    assert_eq!(
        changes.collect::<Vec<_>>(),
        ["ready", "busy", "refused", "refused", "ready", "busy"]
    );
}

/// Case d of the second review of #41, for the name of a file.
#[test]
fn a_disk_that_does_not_find_a_name_prevents_no_stop() {
    let done = play(&Story {
        requests_ms: vec![400, 1700],
        stop_ms: 1800,
        disk_hangs_ms: Some(300),
        ..Story::default()
    });
    let unavailable = RejectionReason::FilenameUnavailable;
    let expected = [unavailable, RejectionReason::ShuttingDown];
    assert_eq!(rejections(&done), expected);
    assert_eq!(done.count("acknowledgement"), 0);
    // The cameras are closed although the disk still hangs.
    let stop = time_of(&done, "shutdown-requested");
    assert!(time_of(&done, "acquisition-stopped") < stop + 50_000_000);
}

/// Case d of the second review of #41, for the publication.
#[test]
fn a_disk_that_does_not_finish_a_recording_prevents_no_stop() {
    let done = play(&Story {
        requests_ms: vec![400],
        stop_ms: 460,
        disk_hangs_ms: Some(445),
        ..Story::default()
    });
    assert_eq!(done.outcome.summary.publication_failures, 1);
    let [unfinished] = &done.outcome.unfinished[..] else {
        panic!("{}", done.log());
    };
    let stem = done.accepted[0].path.strip_suffix(".h5").unwrap();
    assert_eq!(unfinished, &format!("{stem}.incomplete.h5"));
    let problem = done.outcome.problem.as_ref().unwrap();
    assert_eq!(problem.kind, ErrorType::Publication);
    assert!(problem.message.contains(unfinished.as_str()));
    let stop = time_of(&done, "shutdown-requested");
    let closed = time_of(&done, "acquisition-stopped");
    assert!(closed < stop + 50 * MS);
    // The disk never replies. The writer deadline, within one simulated tick,
    // must end the wait before the simulation reaches its own iteration limit.
    let waited = time_of(&done, "shutdown-complete") - closed;
    let budget = super::bench::WRITER_WAIT_MS * MS;
    assert!((budget..=budget + MS).contains(&waited), "{waited}");
    let EventBody::ShutdownComplete(end) = &done.events.last().unwrap().body else {
        panic!("{}", done.log());
    };
    assert_eq!(end.stopped.outstanding_segments, 1);
}

#[test]
fn an_older_writer_cannot_start_the_wait_while_images_are_still_coming() {
    // At 200 Hz each window collects three more seconds of images. The first
    // writer answers after the stop, over two seconds before the second can start.
    let prompt = DiskTurn::PROMPT;
    let slow = DiskTurn {
        before_ms: 500,
        ..prompt
    };
    for auto_recovery in [false, true] {
        let done = play(&Story {
            auto_recovery,
            post: 600,
            requests_ms: vec![350, 3500],
            stop_ms: 3600,
            disk: vec![prompt, slow, prompt, prompt, slow],
            ..Story::default()
        });
        let first = time_of(&done, "writer-complete");
        assert!(first > time_of(&done, "shutdown-requested"));
        assert!(time_of(&done, "acquisition-stopped") > first + 2_000_000_000);
        assert_eq!(done.outcome.problem, None, "{}", done.log());
        assert_eq!(done.outcome.summary.saved_valid, 2);
    }
}

#[test]
fn a_thread_that_panics_while_it_writes_loses_only_its_own_recording() {
    let turn = DiskTurn::PROMPT;
    let done = play(&Story {
        requests_ms: vec![400, 460],
        // The name and the file of the first recording, and then those of the second one.
        disk: vec![
            turn,
            DiskTurn {
                before_ms: 90,
                fate: Fate::Panics,
                ..turn
            },
            turn,
            turn,
            turn,
        ],
        ..Story::default()
    });
    let summary = done.outcome.summary;
    assert_eq!(
        (summary.saved_valid, summary.publication_failures),
        (1, 1),
        "{}",
        done.log()
    );
    assert_eq!(done.usage.retained, 0);
    let problem = done.outcome.problem.unwrap();
    assert_eq!(problem.kind, ErrorType::Publication);
    assert!(
        problem.message.contains("a synthetic mistake"),
        "{problem:?}"
    );
}

#[test]
fn a_log_that_cannot_be_written_ends_the_session_and_keeps_the_recording() {
    let done = play(&Story {
        requests_ms: vec![400],
        stop_ms: 5000,
        log_fails_ms: Some(410),
        ..Story::default()
    });
    assert_eq!(done.outcome.summary.saved_valid, 1);
    let problem = done.outcome.problem.unwrap();
    assert!(
        problem.message.contains("session log"),
        "{}",
        problem.message
    );
}

/// The writer is slow, so the fault comes while it already has the permission to publish.
#[test]
fn a_fault_after_the_proof_leaves_a_recording_valid() {
    let done = play(&Story {
        requests_ms: vec![400],
        stop_ms: 3000,
        troubles: vec![Trouble::Silent {
            camera: 0,
            pulse: 190,
        }],
        disk: vec![DiskTurn {
            before_ms: 200,
            ..DiskTurn::PROMPT
        }],
        ..Story::default()
    });
    assert_eq!(done.outcome.summary.saved_valid, 1, "{}", done.log());
    assert!(done.outcome.problem.is_some());
    assert_eq!(done.report.outcome(), RunOutcome::Explained);
}

/// At 403 ms the boundary has arrived and the camera inbox first goes quiet.
#[test]
fn a_stop_at_commit_counts_even_behind_several_batches_of_keys() {
    for with_signals in [false, true] {
        for keys in [0, 150] {
            let mut requests_ms = vec![400];
            requests_ms.extend(std::iter::repeat_n(403, keys));
            let story = Story {
                requests_ms,
                stop_ms: 403,
                pauses_us: vec![1000],
                ..Story::default()
            };
            let done = play_with_inputs(&story, with_signals);
            assert_eq!(done.outcome.summary.accepted(), 0, "{}", done.log());
            assert_eq!(done.count("acknowledgement"), 0);
            assert_eq!(
                rejections(&done).last(),
                Some(&RejectionReason::ShuttingDown)
            );
            let start = done.events[0].monotonic_ns.0;
            assert!(time_of(&done, "shutdown-requested") <= start + 405_000_000);
        }
    }
}

#[test]
fn a_clear_stop_flag_allows_commit_while_keys_are_still_queued() {
    let mut requests_ms = vec![400];
    requests_ms.extend(std::iter::repeat_n(403, 150));
    let story = Story {
        requests_ms,
        stop_ms: 404,
        pauses_us: vec![1000],
        ..Story::default()
    };
    let done = play_with_inputs(&story, true);
    assert_eq!(done.outcome.summary.saved_valid, 1, "{}", done.log());
    assert_eq!(done.accepted.len(), 1);
}

/// The images of the pulse are there at 404.7 ms, but the session gets them long after the
/// request. An empty inbox does not show that.
#[test]
fn no_image_from_before_the_request_comes_after_the_boundary() {
    let done = play(&Story {
        requests_ms: vec![410],
        troubles: vec![Trouble::SlowCopy {
            pulse: 79,
            us: 11_000,
        }],
        ..Story::default()
    });
    assert_eq!(done.outcome.summary.saved_valid, 1, "{}", done.log());
    // The next image waited in the driver at that time.
    assert!(done.accepted[0].boundary >= 80, "{:?}", done.accepted);
}

/// The copy stalls after the key press, while the disk looks for a name.
#[test]
fn groups_queued_during_reservation_are_drained_before_commit() {
    let story = Story {
        requests_ms: vec![400],
        disk: vec![DiskTurn {
            before_ms: 20,
            ..DiskTurn::PROMPT
        }],
        troubles: vec![Trouble::SlowCopy {
            pulse: 80,
            us: 35_000,
        }],
        ..Story::default()
    };
    let done = play(&story);
    assert_eq!(done.outcome.summary.saved_valid, 1, "{}", done.log());
    assert!(!done.accepted[0].group_waiting, "{:?}", done.accepted);
    check(&story, &done);

    // Reserving the name does not restart the deadline.
    let done = play(&Story {
        boundary_timeout_ms: 30,
        ..story
    });
    assert_eq!(rejections(&done), [RejectionReason::BoundaryUnavailable]);
    assert_eq!(done.count("acknowledgement"), 0);
    assert_eq!(done.usage.retained, 0);
}

#[test]
fn a_request_is_refused_if_nobody_knows_its_boundary() {
    let done = play(&Story {
        requests_ms: vec![400],
        stop_ms: 1600,
        troubles: vec![Trouble::NoBoundary],
        ..Story::default()
    });
    assert_eq!(rejections(&done), [RejectionReason::BoundaryUnavailable]);
    assert_eq!(done.count("acknowledgement"), 0);
    assert_eq!(done.outcome.problem, None);
}

/// The camera process found the boundary and received the next group
/// while the session was still waiting for the boundary message.
#[test]
fn counter_coverage_includes_a_single_post_frame_received_before_commitment() {
    let story = Story {
        requests_ms: vec![410],
        post: 1,
        report_every_us: 240_000,
        troubles: vec![
            Trouble::SlowMessages { ms: 6 },
            Trouble::BoardLoss { camera: 1, ms: 600 },
        ],
        auto_recovery: false,
        ..Story::default()
    };
    let done = play(&story);
    assert_eq!(done.outcome.summary.saved_valid, 1, "{}", done.log());
    let (decided, committed) = done
        .events
        .iter()
        .find_map(|event| {
            let EventBody::Request(request) = &event.body else {
                return None;
            };
            let Decision::Accepted {
                boundary_committed_ns,
                ..
            } = &request.decision
            else {
                return None;
            };
            Some((request.decision_timestamp_ns, *boundary_committed_ns))
        })
        .unwrap();
    let received = done
        .events
        .iter()
        .find_map(|event| match &event.body {
            EventBody::CaptureComplete(capture) => capture.last_received_ns,
            _ => None,
        })
        .unwrap();
    assert!(decided < received && received < committed, "{}", done.log());
    assert_eq!(
        done.report.count(RequestState::Valid),
        1,
        "{}",
        done.report.text()
    );
    check(&story, &done);
}

/// A report at 480 ms covers the last image. The acknowledgement or the
/// comparison with the pulse counter delays handover past that report.
#[test]
fn counter_coverage_survives_delayed_acknowledgement_and_pairing() {
    for delayed_ack in [true, false] {
        let mut troubles = vec![Trouble::BoardLoss { camera: 1, ms: 600 }];
        if !delayed_ack {
            // The camera process keeps sending transport counters, but skips
            // pulse readings until the recorder catches up.
            troubles.push(Trouble::Away {
                ms: 425,
                until_ms: 515,
            });
        }
        let story = Story {
            requests_ms: vec![410],
            acknowledgement_ms: if delayed_ack { 125 } else { 8 },
            report_every_us: 240_000,
            troubles,
            auto_recovery: false,
            ..Story::default()
        };
        let done = play(&story);
        assert_eq!(done.outcome.summary.saved_valid, 1, "{}", done.log());
        let complete = time_of(&done, "capture-complete");
        let fault = time_of(&done, "integrity-fault");
        let received =
            done.first_pulse.unwrap() + Done::received(done.accepted[0].boundary + story.post);
        let capture = done
            .events
            .iter()
            .position(|event| event.body.name() == "capture-complete")
            .unwrap();
        let EventBody::CaptureComplete(captured) = &done.events[capture].body else {
            unreachable!()
        };
        let receipt = captured.last_received_ns.unwrap().0;
        assert!(receipt <= received && received - receipt < MS);
        let mut reports = done.events.iter().enumerate().filter_map(|(line, event)| {
            let EventBody::IntegrityCounters(report) = &event.body else {
                return None;
            };
            let sampled = report.sampled_at_ns.unwrap().0;
            let logged = event.monotonic_ns.0;
            (receipt < sampled && logged < fault).then_some((line, sampled, logged))
        });
        let (line, sampled, logged) = reports.next().unwrap();
        assert!(
            received < sampled && sampled < complete && sampled <= logged,
            "{}",
            done.log()
        );
        // When the pulse readings resume, the recorder processes the last
        // group and the queued report on the same turn, in that order.
        if delayed_ack {
            assert!(line < capture && logged < complete, "{}", done.log());
        } else {
            assert!(line > capture && logged == complete, "{}", done.log());
        }
        assert_eq!(reports.next(), None);
        assert!(complete < fault);
        assert_eq!(
            done.report.count(RequestState::Valid),
            1,
            "{}",
            done.report.text()
        );
        assert_eq!(done.report.outcome(), RunOutcome::Explained);
    }
}

/// The recorder catches up on the same turn with both the 200 ms reading
/// after the last image and the rise found at 300 ms.
#[test]
fn a_delayed_counter_report_and_a_later_rise_are_logged_on_the_same_turn() {
    let story = Story {
        capacity: 1,
        pre: 1,
        post: 1,
        report_every_us: 100_000,
        auto_recovery: false,
        requests_ms: vec![100],
        stop_ms: 493,
        troubles: vec![
            Trouble::Away {
                ms: 97,
                until_ms: 789,
            },
            Trouble::BoardLoss { camera: 0, ms: 189 },
        ],
        pauses_us: vec![
            918, 288, 1690, 394, 708, 951, 1991, 1407, 1790, 2612, 1746, 2515, 1691, 647, 930,
            3588, 1026, 1894, 1035, 958, 1409, 816, 599,
        ],
        disk: vec![DiskTurn {
            before_ms: 0,
            after_ms: 0,
            fate: Fate::Written,
        }],
        ..Story::default()
    };
    let done = play(&story);
    assert_eq!(done.outcome.summary.saved_valid, 1, "{}", done.log());
    let fault = done
        .events
        .iter()
        .position(|event| matches!(&event.body, EventBody::IntegrityFault(_)))
        .unwrap();
    let EventBody::IntegrityFault(event) = &done.events[fault].body else {
        unreachable!()
    };
    let cam_recorder_events::FaultEvidence::Transport(rise) = &event.fault.evidence else {
        panic!("{}", done.log())
    };
    assert_eq!(rise.camera_id, "SYN-0");
    assert_eq!(rise.increments.get("overflow_count"), Some(&1));
    let logged = done.events[fault].monotonic_ns;
    let earlier = &done.events[..fault];
    assert!(earlier.iter().any(|event| {
        event.monotonic_ns == logged && matches!(event.body, EventBody::WriterComplete(_))
    }));
    let received = earlier
        .iter()
        .find_map(|event| match &event.body {
            EventBody::CaptureComplete(end) => end.last_received_ns,
            _ => None,
        })
        .unwrap();
    let fresh = earlier.iter().any(|event| {
        let EventBody::IntegrityCounters(report) = &event.body else {
            return false;
        };
        event.monotonic_ns == logged
            && report.error.is_none()
            && report.unavailable.len() == story.cameras
            && report
                .unavailable
                .values()
                .all(|missing| !missing.iter().any(|name| name == "overflow_count"))
            && report
                .sampled_at_ns
                .is_some_and(|at| received < at && at < logged)
    });
    assert!(fresh, "{}", done.log());
    check(&story, &done);
}

/// Nobody knows of a loss that the board counts before it is asked again.
#[test]
fn a_recording_waits_for_a_counter_report_from_after_its_last_image() {
    let done = play(&Story {
        requests_ms: vec![410],
        stop_ms: 3000,
        report_every_us: 300_000,
        troubles: vec![Trouble::BoardLoss { camera: 1, ms: 415 }],
        ..Story::default()
    });
    let summary = done.outcome.summary;
    assert_eq!(
        (summary.accepted(), summary.saved_valid),
        (1, 0),
        "{}",
        done.log()
    );
    assert_eq!(done.report.outcome(), RunOutcome::Explained);
}

/// The counter was good at 300 ms, so what it shows later can have happened in the recording.
#[test]
fn a_loss_that_a_counter_shows_only_after_it_was_unreadable_concerns_the_recording() {
    let story = |troubles| Story {
        requests_ms: vec![410],
        stop_ms: 1300,
        report_every_us: 300_000,
        troubles,
        ..Story::default()
    };
    let unreadable = |ms, until_ms| Trouble::Unreadable {
        camera: 1,
        ms,
        until_ms,
    };
    let loss = Trouble::BoardLoss { camera: 1, ms: 415 };
    for (troubles, saved_valid) in [
        (vec![unreadable(500, 700), loss], 0),
        // Until the end nobody knows.
        (vec![unreadable(500, 9000), loss], 0),
        (vec![unreadable(500, 9000)], 0),
        (vec![unreadable(500, 700)], 1),
        // Nobody can wait for a counter that this board does not have.
        (vec![unreadable(0, 9000)], 1),
        // The counter of the other camera was good in between.
        (
            vec![
                unreadable(500, 700),
                Trouble::BoardLoss { camera: 0, ms: 700 },
            ],
            1,
        ),
    ] {
        let story = story(troubles);
        let done = play(&story);
        check(&story, &done);
        let summary = done.outcome.summary;
        assert_eq!(
            (summary.accepted(), summary.saved_valid),
            (1, saved_valid),
            "{:?}\n{}",
            story.troubles,
            done.log()
        );
    }
}

/// Camera 1 covered the last image before publication. Its rise at the
/// 300 ms report makes inspect check camera 0's earlier readings too.
#[test]
fn inspect_is_conservative_when_another_camera_has_no_baseline_before_a_rise() {
    let mut story = Story {
        capacity: 1,
        pre: 1,
        post: 1,
        report_every_us: 100_000,
        auto_recovery: false,
        requests_ms: vec![107],
        stop_ms: 637,
        pauses_us: vec![200; 4],
        disk: vec![DiskTurn {
            before_ms: 0,
            after_ms: 0,
            fate: Fate::Written,
        }],
        ..Story::default()
    };
    for (until_ms, loss, state, outcome) in [
        // First value in the very report that found the rise.
        (190, true, RequestState::Doubtful, RunOutcome::Doubtful),
        // First value in the preceding report.
        (100, true, RequestState::Valid, RunOutcome::Explained),
        (9000, true, RequestState::Doubtful, RunOutcome::Doubtful),
        (9000, false, RequestState::Valid, RunOutcome::Explained),
    ] {
        story.troubles = vec![Trouble::Unreadable {
            camera: 0,
            ms: 0,
            until_ms,
        }];
        if loss {
            story
                .troubles
                .push(Trouble::BoardLoss { camera: 1, ms: 189 });
        }
        let done = play(&story);
        if loss {
            assert!(time_of(&done, "writer-complete") < time_of(&done, "integrity-fault"));
        } else {
            assert_eq!(done.count("integrity-fault"), 0);
        }
        assert_eq!(done.outcome.summary.saved_valid, 1);
        check(&story, &done);
        assert_eq!(
            done.report.requests()[0].state,
            state,
            "{}",
            done.report.text()
        );
        assert_eq!(done.report.outcome(), outcome, "{}", done.report.text());
    }
}

// The writer gets permission at about 510 ms. Delay its publication or its answer.
fn fault_during_publication(publication: DiskTurn) -> Story {
    Story {
        requests_ms: vec![400],
        report_every_us: 100_000,
        disk: vec![DiskTurn::PROMPT, DiskTurn::PROMPT, publication],
        accused_ms: Some(650),
        ..Story::default()
    }
}

#[test]
fn a_fault_takes_back_a_permission_that_the_writer_has_not_used() {
    let story = fault_during_publication(DiskTurn {
        before_ms: 300,
        ..DiskTurn::PROMPT
    });
    let done = play(&story);
    check(&story, &done);
    assert_eq!(done.outcome.summary.saved_invalid, 1, "{}", done.log());
    assert_eq!(done.report.outcome(), RunOutcome::Explained);
}

/// A published file keeps its original verdict. The session must name it and count it as
/// invalid, even if the writer only reports its success after the fault.
#[test]
fn a_fault_after_publication_counts_as_invalid_even_if_the_writer_answers_later() {
    for after_ms in [1, 300] {
        let story = fault_during_publication(DiskTurn {
            after_ms,
            ..DiskTurn::PROMPT
        });
        let done = play(&story);
        let answered = time_of(&done, "writer-complete");
        let fault = time_of(&done, "integrity-fault");
        if after_ms == 1 {
            assert!(time_of(&done, "capacity-released") < fault);
        } else {
            assert!(fault < answered);
        }
        check(&story, &done);
        check_refuted_publication(&done);
    }
}

/// The numbers of a whole acquisition can be wrong, and then no image is sure.
#[test]
fn counts_that_contradict_a_published_recording_are_told_with_its_name() {
    let done = play(&Story {
        requests_ms: vec![400],
        troubles: vec![Trouble::ImageUncounted],
        ..Story::default()
    });
    check_refuted_publication(&done);
}

fn check_refuted_publication(done: &Done) {
    let summary = done.outcome.summary;
    assert_eq!(
        (summary.saved_valid, summary.saved_invalid),
        (0, 1),
        "{}",
        done.log()
    );
    let EventBody::ShutdownComplete(end) = &done.events.last().unwrap().body else {
        panic!("no shutdown summary");
    };
    assert_eq!(end.summary, summary);
    let path = &done.accepted[0].path;
    assert!(Path::new(path).exists());
    let notices = done
        .outcome
        .notices
        .iter()
        .filter(|notice| notice.contains(path));
    assert_eq!(notices.count(), 1, "{}", done.log());
    let named = done.events.iter().filter(|event| {
        matches!(&event.body, EventBody::IntegrityFault(fault)
            if fault.segment.as_ref().is_some_and(|segment| segment.event_id.as_str() == path))
    });
    assert_eq!(named.count(), 1, "{}", done.log());
    assert_eq!(done.report.count(RequestState::Valid), 0);
    assert_eq!(done.report.count(RequestState::Contradictory), 1);
    assert!(done.outcome.problem.is_some());
}

#[test]
fn a_failed_sync_does_not_hide_a_later_fault_in_a_visible_recording() {
    let done = play(&Story {
        requests_ms: vec![400],
        troubles: vec![Trouble::ImageUncounted],
        disk: vec![DiskTurn {
            fate: Fate::SyncFails,
            ..DiskTurn::PROMPT
        }],
        ..Story::default()
    });
    let summary = done.outcome.summary;
    assert_eq!(summary.publication_failures, 1, "{}", done.log());
    assert_eq!((summary.saved_valid, summary.saved_invalid), (0, 0));
    assert_eq!(done.count("writer-failure"), 1);
    assert_eq!(done.count("writer-complete"), 0);
    let path = &done.accepted[0].path;
    assert!(Path::new(path).exists());
    assert!(
        done.outcome.notices.iter().any(|message| {
            message.contains(path) && message.contains("not use it as a valid recording")
        }),
        "{:?}",
        done.outcome.notices
    );
    assert!(
        done.events.iter().any(|event| {
            matches!(&event.body, EventBody::IntegrityFault(fault)
            if fault.segment.as_ref().is_some_and(|segment| segment.event_id.as_str() == path))
        }),
        "{}",
        done.log()
    );
}

/// Then nobody knows what the board has counted in the meantime.
#[test]
fn a_recording_is_not_valid_if_the_camera_process_ends_before_the_next_counter_report() {
    let story = |troubles| Story {
        requests_ms: vec![410],
        stop_ms: 3000,
        report_every_us: 300_000,
        troubles,
        ..Story::default()
    };
    let loss = Trouble::BoardLoss { camera: 1, ms: 415 };
    for troubles in [
        vec![Trouble::Dies { ms: 570 }],
        vec![loss, Trouble::Dies { ms: 570 }],
    ] {
        let done = play(&story(troubles));
        let summary = done.outcome.summary;
        let counts = (summary.accepted(), summary.saved_valid);
        assert_eq!(counts, (1, 0), "{}", done.log());
        assert!(done.count("capture-complete") == 1 && done.count("integrity-fault") > 0);
    }
    // The report at 600 ms has come in time.
    let done = play(&story(vec![Trouble::Dies { ms: 700 }]));
    assert_eq!(done.outcome.summary.saved_valid, 1, "{}", done.log());
}

/// The window is full, but the readings that would prove it are missing.
#[test]
fn a_recording_without_a_proof_is_kept_as_invalid_if_the_camera_process_ends() {
    let story = Story {
        requests_ms: vec![400],
        troubles: vec![
            Trouble::NoPulseReadings { ms: 0 },
            Trouble::Dies { ms: 460 },
        ],
        ..Story::default()
    };
    let done = play(&story);
    check(&story, &done);
    assert_eq!(done.outcome.summary.saved_invalid, 1, "{}", done.log());
    let problem = done.outcome.problem.unwrap();
    assert!(problem.message.contains("synthetic end"), "{problem:?}");
}

#[test]
fn a_missing_answer_to_a_trigger_is_a_warning_if_the_image_came() {
    let story = Story {
        requests_ms: vec![400],
        troubles: vec![Trouble::NoAnswers { camera: 1, ms: 415 }],
        ..Story::default()
    };
    let done = play(&story);
    check(&story, &done);
    assert_eq!(done.outcome.summary.saved_valid, 1, "{}", done.log());
    assert_eq!(done.outcome.problem, None);
    assert_eq!(done.count("integrity-fault"), 0);
    let notices = &done.outcome.notices;
    assert!(notices[0].contains("SYN-1 did not confirm"), "{notices:?}");
    assert_eq!(notices.len(), 1);
}

/// Next to the fault, a notice that every image came would only confuse.
#[test]
fn a_missing_answer_is_no_warning_of_its_own_if_an_image_is_missing() {
    let (camera, pulse) = (1, 90);
    for missing in [
        Trouble::Skip { camera, pulse },
        Trouble::Lose { camera, pulse },
        Trouble::Corrupt { camera, pulse },
    ] {
        let done = play(&Story {
            troubles: vec![Trouble::NoAnswers { camera, ms: 300 }, missing],
            ..Story::default()
        });
        assert!(done.outcome.problem.is_some());
        let mut notices = done.outcome.notices.iter();
        let is_told = notices.any(|notice| notice.contains("did not confirm"));
        assert!(!is_told, "{missing:?}: {:?}", done.outcome.notices);
    }
}

/// Everything that a decision needs comes in time, but the session comes too late to it.
#[test]
fn a_request_is_not_accepted_after_its_time() {
    let story = |late_us| Story {
        requests_ms: vec![400],
        boundary_timeout_ms: 1,
        late_us,
        disk: vec![DiskTurn {
            before_ms: 0,
            after_ms: 0,
            ..DiskTurn::PROMPT
        }],
        ..Story::default()
    };
    assert_eq!(play(&story(0)).outcome.summary.saved_valid, 1);
    let done = play(&story(500));
    assert_eq!(rejections(&done), [RejectionReason::BoundaryUnavailable]);
    assert_eq!(done.count("boundary-unavailable"), 1);
    assert_eq!(done.outcome.summary.accepted(), 0);
}

#[test]
fn the_problem_names_the_camera_and_the_counter() {
    let done = play(&Story {
        requests_ms: vec![400],
        troubles: vec![Trouble::BoardLoss { camera: 1, ms: 415 }],
        ..Story::default()
    });
    let message = done.outcome.problem.unwrap().message;
    let is_named = message.starts_with("Camera SYN-1: ") && message.contains("(overflow_count +1)");
    assert!(is_named, "{message}");
}

/// Nobody else says that no more readings come. The camera process can hang in one.
#[test]
fn counters_that_are_not_read_any_more_end_the_session() {
    for (trouble, name, saved_valid) in [
        // The counts of the end still prove the recording.
        (Trouble::NoPulseReadings { ms: 300 }, "the pulse counter", 1),
        (
            Trouble::NoReports { ms: 300 },
            "the counters of the board",
            0,
        ),
    ] {
        let done = play(&Story {
            requests_ms: vec![400],
            stop_ms: 5000,
            troubles: vec![trouble],
            ..Story::default()
        });
        let summary = done.outcome.summary;
        assert_eq!(summary.saved_valid, saved_valid, "{}", done.log());
        let problem = done.outcome.problem.as_ref().unwrap();
        assert!(problem.message.starts_with(name), "{}", problem.message);
        let started = done.events[0].monotonic_ns.0;
        assert!(time_of(&done, "shutdown-requested") < started + 1_500_000_000);
    }
}

/// The session is so busy with other messages that it seldom finds none left.
#[test]
fn a_counter_that_is_not_read_any_more_is_noticed_among_other_messages() {
    let done = play(&Story {
        front: true,
        requests_ms: vec![400],
        stop_ms: 8000,
        pauses_us: vec![1000],
        busy_ms: 1100,
        troubles: vec![Trouble::NoReports { ms: 300 }],
        ..Story::default()
    });
    let problem = done.outcome.problem.as_ref().unwrap();
    let name = "the counters of the board";
    assert!(problem.message.starts_with(name), "{}", problem.message);
    let started = done.events[0].monotonic_ns.0;
    assert!(time_of(&done, "shutdown-requested") < started + 1_500_000_000);
}

/// In every report one counter has no value, but each one has a value in every second report.
#[test]
fn counters_that_take_turns_to_have_no_value_end_nothing() {
    let story = Story {
        requests_ms: vec![780],
        stop_ms: 2500,
        troubles: vec![Trouble::Alternating { ms: 100 }],
        ..Story::default()
    };
    let done = play(&story);
    check(&story, &done);
    assert_eq!(done.outcome.problem, None);
    assert_eq!(done.outcome.summary.saved_valid, 1);
}

/// The counter is missing for longer than its deadline even though other
/// counters still arrive. The request starts too late to finish its window.
#[test]
fn an_overdue_alternating_counter_interrupts_a_late_recording() {
    let story = Story {
        cameras: 2,
        pre: 1,
        post: 50,
        requests_ms: vec![1200],
        stop_ms: 1800,
        report_every_us: 480_000,
        troubles: vec![Trouble::Alternating { ms: 475 }],
        ..Story::default()
    };
    let done = play(&story);
    assert_eq!(done.outcome.summary.incomplete, 1, "{}", done.log());
    check(&story, &done);
}

/// The name of the recording comes only after the limit for the counters is over.
#[test]
fn no_request_is_accepted_once_a_counter_is_overdue() {
    let done = play(&Story {
        requests_ms: vec![1000],
        stop_ms: 1800,
        pauses_us: vec![5000],
        troubles: vec![Trouble::NoReports { ms: 300 }],
        ..Story::default()
    });
    assert_eq!(done.outcome.summary.accepted(), 0, "{}", done.log());
    assert_eq!(done.count("acknowledgement"), 0);
}

/// The camera process leaves out readings of the pulse counter as long as nobody reads them.
#[test]
fn a_recorder_that_was_stopped_for_longer_than_the_limit_goes_on() {
    let story = Story {
        requests_ms: vec![200, 1700],
        stop_ms: 2500,
        troubles: vec![Trouble::Away {
            ms: 400,
            until_ms: 1500,
        }],
        ..Story::default()
    };
    let done = play(&story);
    check(&story, &done);
    assert_eq!(done.outcome.problem, None, "{}", done.log());
    assert_eq!(done.outcome.summary.saved_valid, 2);
}

/// The bench checks that nobody calls the session eligible before.
#[test]
fn a_session_waits_for_the_first_look_at_the_front_input() {
    let story = |until_ms| Story {
        front: true,
        requests_ms: vec![400, 700],
        stop_ms: 3000,
        troubles: vec![Trouble::NoInput { ms: 0, until_ms }],
        ..Story::default()
    };
    let done = play(&story(500));
    assert_eq!(rejections(&done), [RejectionReason::NotArmed]);
    assert_eq!(done.outcome.summary.saved_valid, 1, "{}", done.log());
    assert_eq!(done.outcome.problem, None);

    let done = play(&story(u64::MAX / 2_000_000));
    assert_eq!(done.outcome.summary.accepted(), 0);
    assert_eq!(done.count("trigger-eligibility"), 0);
    let problem = done.outcome.problem.unwrap();
    assert!(
        problem.message.starts_with("The front input"),
        "{problem:?}"
    );
}

#[test]
fn a_front_input_that_is_not_read_any_more_ends_the_session() {
    let story = Story {
        front: true,
        requests_ms: vec![1000],
        stop_ms: 5000,
        troubles: vec![Trouble::NoInput {
            ms: 500,
            until_ms: 9000,
        }],
        ..Story::default()
    };
    let done = play(&story);
    check(&story, &done);
    // Its images are not concerned.
    assert_eq!(done.outcome.summary.saved_valid, 1, "{}", done.log());
    let started = done.events[0].monotonic_ns.0;
    assert!(time_of(&done, "acquisition-stopped") < started + 2_000_000_000);
    let problem = done.outcome.problem.unwrap();
    assert!(
        problem.message.starts_with("The front input"),
        "{problem:?}"
    );
}

/// The writer has the permission, but the disk hangs before it uses it.
#[test]
fn no_recording_gets_its_final_name_after_the_end_of_the_session() {
    let done = play(&Story {
        requests_ms: vec![400],
        stop_ms: 1000,
        report_every_us: 100_000,
        disk: vec![
            DiskTurn::PROMPT,
            DiskTurn::PROMPT,
            DiskTurn {
                before_ms: 300,
                ..DiskTurn::PROMPT
            },
        ],
        disk_hangs_ms: Some(650),
        ..Story::default()
    });
    assert_eq!(done.outcome.summary.publication_failures, 1);
    assert_eq!(done.outcome.recordings, [""; 0]);
    assert!(!Path::new(&done.accepted[0].path).exists());
}

/// Also in the last image of a window. It seems to be complete then, until the next image
/// shows that one of its own belongs to another pulse.
#[test]
fn a_skipped_trigger_is_found_at_every_place_of_a_window() {
    for request in (455..515).step_by(3) {
        for trouble in [
            Trouble::Skip {
                camera: 0,
                pulse: 101,
            },
            Trouble::HalfRate {
                camera: 1,
                pulse: 101,
            },
        ] {
            let story = Story {
                pre: 2,
                post: 3,
                requests_ms: vec![request],
                troubles: vec![trouble],
                ..Story::default()
            };
            let done = play(&story);
            check(&story, &done);
            assert!(done.outcome.problem.is_some());
        }
    }
}

#[test]
fn a_pulse_longer_than_the_shutdown_wait_is_cut_short_and_the_recording_is_invalid() {
    let story = Story {
        post: 1,
        acknowledgement_ms: 18_446_744_073_709,
        requests_ms: vec![400],
        stop_ms: 450,
        ..Story::default()
    };
    let done = play_with_inputs(&story, true);
    let stop = time_of(&done, "shutdown-requested");
    let waited = time_of(&done, "acquisition-stopped") - stop;
    let limit = crate::Limits::default().final_counts.as_nanos() as u64;
    assert!((limit..limit + 10_000_000).contains(&waited), "{waited}");
    assert_eq!(done.outcome.summary.saved_invalid, 1, "{}", done.log());
    assert_eq!(done.report.count(RequestState::Invalid), 1);
    assert!(done.events.iter().any(|event| matches!(&event.body,
        EventBody::Acknowledgement(pulse) if pulse.failure.is_some() && pulse.low_completed_ns.is_some()
    )));
}

#[test]
fn a_fault_that_spoils_the_recording_ends_the_shutdown_wait_for_its_pulse() {
    let done = play(&Story {
        post: 1,
        acknowledgement_ms: 10_000,
        requests_ms: vec![400],
        stop_ms: 450,
        accused_ms: Some(480),
        ..Story::default()
    });
    let fault = time_of(&done, "integrity-fault");
    assert!(time_of(&done, "acquisition-stopped") < fault + 10_000_000);
    assert_eq!(done.outcome.summary.saved_invalid, 1, "{}", done.log());
}

/// Its window is full, but the acknowledgement is still high, so no writer has it yet. The log
/// has to say that it is full before it tells of the fault, or a reader takes the recording
/// for a spoiled one.
#[test]
fn a_full_recording_that_no_writer_has_yet_survives_a_fault_after_its_last_image() {
    let mut survivors = 0;
    for pulse in 78..86 {
        let story = Story {
            post: 1,
            acknowledgement_ms: 40,
            requests_ms: vec![400],
            troubles: vec![Trouble::Skip { camera: 1, pulse }],
            ..Story::default()
        };
        let done = play(&story);
        check(&story, &done);
        let position = |name: &str| {
            let mut events = done.events.iter();
            events.position(|event| event.body.name() == name)
        };
        let fault = position("integrity-fault").unwrap();
        if done.outcome.summary.saved_valid == 1 && position("writer-start").unwrap() > fault {
            assert!(position("capture-complete").unwrap() < fault);
            survivors += 1;
        }
    }
    assert!(
        survivors > 0,
        "no recording was full and waited at the fault"
    );
}

/// No earlier image of the camera shows the gap.
#[test]
fn a_loss_before_the_first_image_of_a_camera_is_told() {
    for camera in 0..2 {
        let story = Story {
            troubles: vec![Trouble::Lose { camera, pulse: 1 }],
            ..Story::default()
        };
        let done = play(&story);
        check(&story, &done);
        assert_eq!(done.count("frame-loss"), 1, "{}", done.log());
    }
}

/// A recording would name a gain that its images do not have.
#[test]
fn settings_that_the_open_cameras_do_not_have_are_refused() {
    let (requested, readback) = settings(&Story::default(), Path::new("/synthetic"));
    let names: Vec<_> = requested.settings().cameras.keys().copied().collect();
    let revision = Revision::new(0, requested.clone(), requested.applied(&readback).unwrap());
    let revision = revision.unwrap();
    assert!(Cameras::new(&revision, &opened(&names, readback.clone())).is_ok());

    let mut extra = opened(&names, readback.clone());
    let unexpected = cam_recorder_model::CameraName::Camera4;
    assert!(
        extra
            .cameras
            .insert(unexpected, extra.cameras[&names[0]].clone())
            .is_none()
    );
    assert!(matches!(
        Cameras::new(&revision, &extra),
        Err(PlanError::OtherCameras(name)) if name == unexpected
    ));

    let mut swapped = opened(&names, readback.clone());
    let second = swapped.cameras[&names[1]].serial.clone();
    swapped.cameras.get_mut(&names[0]).unwrap().serial = second;
    assert!(matches!(
        Cameras::new(&revision, &swapped),
        Err(PlanError::OtherHardware { .. })
    ));

    let mut other = readback;
    let camera = other.cameras.values_mut().next().unwrap();
    camera.settings.gain_db += 1.0;
    let refused = Cameras::new(&revision, &opened(&names, other));
    assert!(matches!(refused, Err(PlanError::OtherSettings)));
}

/// The only slot is still in use while the next history is collected, so the session is shown
/// as busy all the time.
#[test]
fn a_request_that_began_while_the_history_was_collected_is_refused_although_it_is_full() {
    // The window ends about 430 ms after the start, the history is complete at about 445 ms,
    // and the slot is free at about 500 ms.
    let slow = DiskTurn {
        before_ms: 1,
        after_ms: 60,
        fate: Fate::Written,
    };
    let story = |second_ms, key_ms| Story {
        capacity: 1,
        report_every_us: 20_000,
        requests_ms: vec![400, second_ms],
        keys_ms: vec![0, key_ms],
        stop_ms: 900,
        disk: vec![DiskTurn::PROMPT, slow, DiskTurn::PROMPT],
        ..Story::default()
    };
    let early = play(&story(438, 200));
    assert_eq!(rejections(&early), [RejectionReason::NotArmed]);
    assert_eq!(early.count("acknowledgement"), 2, "{}", early.log());
    let later = play(&story(470, 168));
    assert_eq!(rejections(&later), []);
    assert_eq!(later.outcome.summary.saved_valid, 2);
}

/// The camera process sends only the fault then, and nothing more.
#[test]
fn damaged_images_of_all_cameras_end_an_open_window_at_once() {
    for auto_recovery in [false, true] {
        let story = Story {
            post: 100,
            auto_recovery,
            requests_ms: vec![400],
            stop_ms: 5000,
            troubles: vec![Trouble::CorruptAll { pulse: 100 }],
            ..Story::default()
        };
        let done = play(&story);
        check(&story, &done);
        assert_eq!(done.outcome.summary.incomplete, 1, "{}", done.log());
        let ended = time_of(&done, "acquisition-stopped") - time_of(&done, "integrity-fault");
        assert!(ended < 100_000_000, "{ended} ns");
    }
}

/// The report about the run may not doubt what the session calls valid.
#[test]
fn a_generator_that_misses_a_response_is_no_fault_if_the_images_came() {
    let story = Story {
        requests_ms: vec![400, 1000],
        stop_ms: 1600,
        troubles: vec![Trouble::NoResponse { ms: 700 }],
        ..Story::default()
    };
    let done = play(&story);
    check(&story, &done);
    assert_eq!(done.report.count(RequestState::Valid), 2);
}

/// The driver counts them, but the next image gets the number of the lost one.
#[test]
fn losses_without_a_gap_in_the_numbers_are_in_the_total() {
    let story = Story {
        troubles: [0, 1]
            .map(|camera| Trouble::LoseUnnumbered { camera, pulse: 50 })
            .into(),
        stop_ms: 600,
        ..Story::default()
    };
    let done = play(&story);
    check(&story, &done);
    let losses = done.events.iter().find_map(|event| match &event.body {
        EventBody::AcquisitionStopped(event) => Some(event.observation_losses),
        _ => None,
    });
    assert_eq!(losses, Some(2), "{}", done.log());
    let is_told = |reason: &str| done.log().contains(reason);
    assert!(is_told(
        "the driver lost images without a gap in their numbers"
    ));
}

/// The images themselves have told of the losses.
#[test]
fn known_losses_count_although_the_count_of_the_end_is_missing() {
    let (camera, pulse) = (0, 50);
    let done = play(&Story {
        troubles: vec![
            Trouble::NoAnswers { camera, ms: 100 },
            Trouble::LoseUnnumbered { camera, pulse },
            Trouble::LossesUnknown,
        ],
        stop_ms: 600,
        ..Story::default()
    });
    let losses = done.events.iter().find_map(|event| match &event.body {
        EventBody::AcquisitionStopped(event) => Some(event.observation_losses),
        _ => None,
    });
    assert_eq!(losses, Some(1), "{}", done.log());
    let is_soothing = |notice: &String| notice.contains("every image of it came");
    let notices = &done.outcome.notices;
    assert!(!notices.iter().any(is_soothing), "{notices:?}");
}

/// The fault before has ended the acquisition already, but its images still come.
#[test]
fn an_image_that_is_lost_after_another_fault_is_told_as_well() {
    let camera = 0;
    for loss in [
        Trouble::Corrupt { camera, pulse: 437 },
        Trouble::Lose { camera, pulse: 436 },
    ] {
        let story = Story {
            requests_ms: vec![400],
            report_every_us: 243_838,
            stop_ms: 2195,
            pauses_us: vec![200],
            troubles: vec![Trouble::BoardLoss { camera, ms: 1939 }, loss],
            ..Story::default()
        };
        let done = play(&story);
        check(&story, &done);
        assert_eq!(done.outcome.summary.saved_valid, 1);
    }
}

#[test]
fn a_failed_start_or_lost_process_requests_shutdown_once_without_recovery() {
    for trouble in [
        Trouble::UnsettledStart { starts: 2 },
        Trouble::Dies { ms: 0 },
        Trouble::Dies { ms: 420 },
    ] {
        for managed in [false, true] {
            let done = play(&Story {
                auto_recovery: false,
                replacements: if managed { vec![vec![]] } else { vec![] },
                troubles: vec![trouble],
                ..Story::default()
            });
            assert!(done.outcome.problem.is_some());
            assert_eq!(done.count("recovery-started"), 0);
            let reasons = done.events.iter().filter_map(|event| match &event.body {
                EventBody::ShutdownRequested(request) => Some(request.reason.clone()),
                _ => None,
            });
            assert_eq!(
                reasons.collect::<Vec<_>>(),
                [cam_recorder_events::StopReason::IntegrityFault],
                "{}",
                done.log()
            );
            let mut events = done.events.iter().map(|event| event.body.name());
            assert!(events.any(|name| name == "shutdown-requested"));
            assert!(events.any(|name| name == "acquisition-stopped"));
        }
    }
}

#[test]
fn process_loss_cancels_the_ticket_before_drain() {
    for before_ms in [1, 100] {
        let done = play(&Story {
            requests_ms: vec![400],
            troubles: vec![Trouble::NoBoundary, Trouble::Dies { ms: 420 }],
            disk: vec![DiskTurn {
                before_ms,
                ..DiskTurn::PROMPT
            }],
            ..Story::default()
        });
        assert_eq!(rejections(&done), [RejectionReason::ShuttingDown]);
        assert_eq!(done.count("acknowledgement"), 0);
    }
}

#[test]
fn continuity_begins_at_handoff_even_when_the_writer_is_slow() {
    let done = play(&Story {
        requests_ms: vec![400],
        disk: vec![
            DiskTurn::PROMPT,
            DiskTurn {
                before_ms: 900,
                ..DiskTurn::PROMPT
            },
        ],
        ..Story::default()
    });
    let facts = done
        .events
        .iter()
        .find_map(|event| match &event.body {
            EventBody::PublicationDrained(drained) => Some(&drained.handoff),
            _ => None,
        })
        .unwrap();
    // At 200 Hz, fewer than 150 groups at handoff, nearly 200 at shutdown.
    assert!(
        (80..150).contains(&facts.frame_ids_before["SYN-0"]),
        "{facts:?}"
    );
}

#[test]
fn a_refused_open_must_still_identify_the_same_cameras() {
    use cam_recorder_camera_protocol::CameraError;

    let (requested, readback) = settings(&Story::default(), Path::new("/synthetic"));
    let names: Vec<_> = requested.settings().cameras.keys().copied().collect();
    let first = opened(&names, readback);
    let refused = CameraError::failed("rate too high");
    assert!(Cameras::check_identity(&first, Err(&refused.clone().into())).is_ok());

    // Only the first camera's speed was measured before the refusal.
    let mut partial = first.clone().refused(refused);
    partial.readback.as_mut().unwrap().cameras.remove(&names[1]);
    assert!(Cameras::check_identity(&first, Err(&partial)).is_ok());
    for change in 0..5 {
        let mut wrong = partial.clone();
        let observed = wrong.readback.as_mut().unwrap();
        let camera = observed.cameras.get_mut(&names[0]).unwrap();
        match change {
            0 => camera.serial = first.cameras[&names[1]].serial.clone(),
            1 => camera.model.push('2'),
            2 => camera.connector += 1,
            3 => camera.channel += 1,
            _ => {
                // Even a camera without a speed report can be identified
                // by the hardware ID on its applied settings.
                let settings = &mut observed.applied.cameras;
                let other = settings.remove(&first.cameras[&names[1]].serial).unwrap();
                settings.insert("unexpected".into(), other);
            }
        }
        assert!(
            matches!(
                Cameras::check_identity(&first, Err(&wrong)),
                Err(PlanError::ChangedHardware)
            ),
            "{change}"
        );
    }
    for error in [
        CameraError::UnsettledBaseline,
        CameraError::NotPossibleNow("already open".into()),
    ] {
        assert!(matches!(
            Cameras::check_identity(&first, Err(&error.into())),
            Err(PlanError::InvalidOpenReply)
        ));
    }
}

#[test]
fn connectors_and_dma_channels_are_independent_but_each_must_be_unique() {
    let (requested, readback) = settings(&Story::default(), Path::new("/synthetic"));
    let names: Vec<_> = requested.settings().cameras.keys().copied().collect();
    let applied = requested.applied(&readback).unwrap();
    let revision = Revision::new(0, requested, applied).unwrap();
    let mut group = opened(&names, readback);
    group.cameras.get_mut(&names[0]).unwrap().channel = 1;
    group.cameras.get_mut(&names[1]).unwrap().channel = 0;
    assert!(Cameras::new(&revision, &group).is_ok());
    for (connector, channel) in [(1, 0), (2, 1), (0, 0)] {
        let second = group.cameras.get_mut(&names[1]).unwrap();
        second.connector = connector;
        second.channel = channel;
        assert!(
            matches!(Cameras::new(&revision, &group), Err(PlanError::CameraRoute(name)) if name == names[1])
        );
    }
}

#[test]
fn each_opening_must_fit_the_reported_board_rate() {
    let (requested, readback) = settings(&Story::default(), Path::new("/synthetic"));
    let names: Vec<_> = requested.settings().cameras.keys().copied().collect();
    let applied = requested.applied(&readback).unwrap();
    let required = applied.settings().hardware.frame_rate_hz;
    let revision = Revision::new(0, requested, applied).unwrap();
    let mut first = opened(&names, readback);
    first.board_hz = Some(required * 2.0);
    let mut next = first.clone();
    for limit in [None, Some(required), Some(required * 1.5)] {
        next.board_hz = limit;
        assert!(Cameras::reopened(&revision, &first, &next).is_ok());
    }
    for limit in [required - 1.0, 0.0, f64::NAN, f64::INFINITY] {
        next.board_hz = Some(limit);
        assert!(matches!(
            Cameras::new(&revision, &next),
            Err(PlanError::BoardRate { .. })
        ));
        assert!(matches!(
            Cameras::reopened(&revision, &first, &next),
            Err(PlanError::BoardRate { .. })
        ));
    }
}

#[test]
fn restart_requires_the_same_board_cameras_and_readback() {
    let (requested, readback) = settings(&Story::default(), Path::new("/synthetic"));
    let names: Vec<_> = requested.settings().cameras.keys().copied().collect();
    let revision =
        Revision::new(0, requested.clone(), requested.applied(&readback).unwrap()).unwrap();
    let first = opened(&names, readback);
    let mut next = first.clone();
    next.warnings.push("diagnostic".into());
    next.cameras.get_mut(&names[0]).unwrap().sensor_readout_us += 1.0;
    assert!(Cameras::reopened(&revision, &first, &next).is_ok());
    for change in 0..11 {
        let mut next = first.clone();
        let camera = next.cameras.get_mut(&names[0]).unwrap();
        match change {
            0 => next.board.serial.push('2'),
            1 => next.board.applet.push('2'),
            2 => next.board.sdk_version.push('2'),
            3 => next.generator = names[1],
            4 => camera.channel += 1,
            5 => camera.driver_buffers += 1,
            6 => camera.connector += 1,
            7 => camera.model.push('2'),
            9 => camera.serial.push('2'),
            8 => {
                next.cameras.remove(&names[1]);
            }
            _ => {
                next.applied
                    .cameras
                    .values_mut()
                    .next()
                    .unwrap()
                    .settings
                    .gain_db += 0.0001
            }
        }
        // Tuning checks identity before settings. Only the buffer count
        // and gain in this table may change with the settings.
        assert_eq!(
            Cameras::check_identity(&first, Ok(&next)).is_ok(),
            matches!(change, 5 | 10),
            "{change}"
        );
        assert!(
            Cameras::reopened(&revision, &first, &next).is_err(),
            "{change}"
        );
    }
}

#[test]
fn link_error_rises_belong_to_the_camera_and_acquisition_that_reported_them() {
    let done = play(&Story {
        troubles: vec![
            Trouble::LinkErrors {
                camera: 0,
                count: 3,
            },
            Trouble::Lose {
                camera: 1,
                pulse: 70,
            },
        ],
        replacements: vec![vec![Trouble::LinkErrors {
            camera: 1,
            count: 1,
        }]],
        requests_ms: vec![1200],
        stop_ms: 1800,
        ..Story::default()
    });
    assert_eq!(done.outcome.problem, None, "{}", done.log());
    assert_eq!(done.count("recovery-complete"), 1);
    assert_eq!(done.outcome.summary.saved_valid, 1);
    let links: Vec<_> = done
        .report
        .incidents()
        .iter()
        .filter(|item| {
            item.event == "acquisition-stopped" && item.description.contains("link error")
        })
        .map(|item| (item.acquisition.get(), item.description.as_str()))
        .collect();
    assert_eq!(
        links,
        [
            (1, "camera SYN-0 counted 3 link errors (Crc)"),
            (2, "camera SYN-1 counted 1 link error (Crc)"),
        ]
    );
    assert!(!done.log().contains("link_error_rise.Unavailable"));
    assert!(!done.log().contains("link_error_rise.TooLarge"));
}

#[test]
fn recurring_camera_advice_is_reported_in_its_own_acquisition() {
    let faults = vec![
        Trouble::UnsettledStart { starts: 1 },
        Trouble::NoAnswers { camera: 0, ms: 50 },
        Trouble::Skip {
            camera: 1,
            pulse: 70,
        },
    ];
    let mut replacements = vec![faults.clone(); 15];
    replacements.push(vec![]);
    let done = play(&Story {
        troubles: faults,
        replacements,
        stop_ms: 20_000,
        ..Story::default()
    });
    assert_eq!(done.outcome.problem, None);
    assert_eq!(done.count("recovery-complete"), 16);
    assert!(
        done.outcome.notices.is_empty(),
        "{:?}",
        done.outcome.notices
    );
    for acquisition in 1..=16 {
        let counts = format!("this session ({acquisition} in a row)");
        let warnings: Vec<_> = done
            .events
            .iter()
            .filter_map(|event| match &event.body {
                EventBody::Notice(n)
                    if event.acquisition_index.get() == acquisition
                        && n.message.contains("Faults in ") =>
                {
                    Some(&n.message)
                }
                _ => None,
            })
            .collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("SYN-1"), "{warnings:?}");
        assert!(warnings[0].contains(&counts), "{warnings:?}");
        assert!(warnings[0].contains(&format!("Faults in {acquisition} ")));
        assert!(warnings[0].contains("cable, connector and port"));
        for advice in ["a second time", "SYN-0 did not confirm", "shorter exposure"] {
            assert!(
                done.events.iter().any(|event| {
                    event.acquisition_index.get() == acquisition
                        && matches!(&event.body, EventBody::Notice(n) if n.message.contains(advice))
                }),
                "missing {advice} in acquisition {acquisition}"
            );
        }
    }
}

#[test]
fn old_writer_can_finish_two_acquisitions_later() {
    let done = play(&Story {
        requests_ms: vec![350, 650, 1250],
        stop_ms: 1600,
        troubles: vec![Trouble::Lose {
            camera: 1,
            pulse: 110,
        }],
        replacements: vec![
            vec![Trouble::Corrupt {
                camera: 1,
                pulse: 60,
            }],
            vec![],
        ],
        disk: vec![
            DiskTurn::PROMPT,
            DiskTurn {
                before_ms: 780,
                ..DiskTurn::PROMPT
            },
            DiskTurn::PROMPT,
        ],
        ..Story::default()
    });
    assert_eq!(done.outcome.problem, None, "{}", done.log());
    assert_eq!(done.outcome.summary.saved_valid, 2, "{}", done.log());
    assert_eq!(rejections(&done), [RejectionReason::NotArmed]);
    let old = done
        .events
        .iter()
        .find_map(|event| match &event.body {
            EventBody::PublicationDrained(d) if d.segment.capture_acquisition_index.get() == 1 => {
                Some((event, d))
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(
        done.report.outcome(),
        RunOutcome::Explained,
        "{}",
        done.report.text()
    );
    assert_eq!(old.0.acquisition_index.get(), 3);
    assert_eq!(old.1.reason, cam_recorder_events::DrainReason::Recovery);
    assert!(!old.1.rearm_expected);
    assert!(old.1.handoff.frame_ids_before["SYN-0"] > 70);
    assert_eq!(done.usage.retained, 0);
}

#[test]
fn fresh_history_waits_for_counters_front_input_and_capacity() {
    for pre in [0, 3] {
        let done = play(&Story {
            pre,
            front: true,
            capacity: 1,
            requests_ms: vec![350, 600, 830, 1020, 1310],
            stop_ms: 1700,
            troubles: vec![Trouble::Lose {
                camera: 1,
                pulse: 110,
            }],
            replacements: vec![vec![
                Trouble::NoInput {
                    ms: 0,
                    until_ms: 405,
                },
                Trouble::UnsettledStart { starts: 1 },
            ]],
            disk: vec![
                DiskTurn::PROMPT,
                DiskTurn {
                    before_ms: 810,
                    ..DiskTurn::PROMPT
                },
                DiskTurn::PROMPT,
            ],
            ..Story::default()
        });
        assert_eq!(done.outcome.problem, None, "{}", done.log());
        assert_eq!(done.outcome.summary.saved_valid, 2, "{}", done.log());
        assert_eq!(rejections(&done).len(), 3);
        assert!(rejections(&done).contains(&RejectionReason::WriterBusy));
    }
}

#[test]
fn no_replacement_image_completes_an_interrupted_recording() {
    for auto_recovery in [false, true] {
        let done = play(&Story {
            auto_recovery,
            post: 60,
            requests_ms: vec![350, 950],
            stop_ms: 1500,
            troubles: vec![Trouble::Lose {
                camera: 1,
                pulse: 95,
            }],
            replacements: vec![vec![]],
            ..Story::default()
        });
        assert_eq!(done.outcome.summary.incomplete, 1, "{}", done.log());
        assert_eq!(done.outcome.summary.saved_valid, u64::from(auto_recovery));
        assert_eq!(done.outcome.problem.is_none(), auto_recovery);
        let path = done.accepted[0].path.replace(".h5", ".incomplete.h5");
        let (_, images) = super::bench::pulses(Path::new(&path), &done.accepted[0]);
        for camera in images {
            assert_eq!(camera.last(), Some(&94));
        }
    }
}

#[test]
fn the_next_gate_waits_for_a_report_and_a_live_input_and_rejects_an_old_key() {
    for replacement in [
        vec![Trouble::NoInput {
            ms: 0,
            until_ms: 480,
        }],
        vec![Trouble::Unreadable {
            camera: 0,
            ms: 100,
            until_ms: 380,
        }],
    ] {
        let done = play(&Story {
            front: true,
            requests_ms: vec![570, 650, 1040],
            keys_ms: vec![0, 360, 0],
            stop_ms: 1450,
            troubles: vec![Trouble::Lose {
                camera: 1,
                pulse: 65,
            }],
            replacements: vec![replacement],
            ..Story::default()
        });
        assert_eq!(
            rejections(&done),
            [RejectionReason::NotArmed, RejectionReason::NotArmed],
            "{}",
            done.log()
        );
        assert_eq!(done.outcome.summary.saved_valid, 1);
    }
}

/// The writer of the first acquisition still holds the only slot, so the
/// replacement cameras cannot rearm before the writer reports the full disk.
fn delayed_writer_failure() -> Story {
    Story {
        capacity: 1,
        requests_ms: vec![350],
        stop_ms: 1600,
        troubles: vec![Trouble::Lose {
            camera: 1,
            pulse: 110,
        }],
        replacements: vec![vec![]],
        disk: vec![
            DiskTurn::PROMPT,
            DiskTurn {
                before_ms: 450,
                fate: Fate::Fails,
                ..DiskTurn::PROMPT
            },
        ],
        ..Story::default()
    }
}

#[test]
fn a_writer_failure_during_recovery_determines_the_publication_status() {
    for log_fails_ms in [None, Some(620)] {
        let mut done = play(&Story {
            log_fails_ms,
            ..delayed_writer_failure()
        });
        assert!(time_of(&done, "recovery-started") < time_of(&done, "writer-failure"));
        assert_eq!(done.count("recovery-failed"), 1);
        assert_eq!(done.count("recovery-complete"), 0);
        let problem = done.outcome.problem.as_ref().unwrap();
        assert_eq!(problem.kind, ErrorType::Publication);
        assert!(problem.message.contains("disk is full"), "{problem:?}");
        assert_eq!(done.outcome.summary.publication_failures, 1);
        let log_warning = done
            .outcome
            .notices
            .iter()
            .any(|message| message.contains("session log"));
        assert_eq!(log_warning, log_fails_ms.is_some());
        assert_eq!(status(&done), Outcome::PublicationFailed);
        // Earlier recorders emitted the untyped episode failure on its own.
        done.events
            .retain(|event| !matches!(event.body, EventBody::Failure(_)));
        assert_eq!(status(&done), Outcome::PublicationFailed);
    }
}

#[test]
fn unknown_outputs_take_precedence_even_if_the_writer_fails_after_camera_shutdown() {
    let done = play(&Story {
        troubles: vec![Trouble::Dies { ms: 460 }],
        replacements: vec![],
        ..delayed_writer_failure()
    });
    assert!(time_of(&done, "acquisition-stopped") < time_of(&done, "writer-failure"));
    let problem = done.outcome.problem.as_ref().unwrap();
    assert_eq!(problem.kind, ErrorType::Hardware);
    assert!(problem.message.contains("outputs"), "{problem:?}");
    assert!(
        done.outcome
            .notices
            .iter()
            .any(|message| message.contains("disk is full"))
    );
    assert_eq!(done.outcome.summary.publication_failures, 1);
    assert_eq!(status(&done), Outcome::RecordingFailed);
}

#[test]
fn late_invalidations_name_every_file_without_hiding_a_later_failure() {
    for log_fails_ms in [None, Some(1_300)] {
        let done = play(&Story {
            requests_ms: vec![350, 550],
            troubles: vec![
                Trouble::ImageUncounted,
                Trouble::Corrupt {
                    camera: 1,
                    pulse: 180,
                },
            ],
            replacements: vec![vec![]],
            stop_ms: 1_600,
            log_fails_ms,
            ..Story::default()
        });
        assert_eq!(done.count("recovery-complete"), 1);
        assert_eq!(done.outcome.summary.saved_invalid, 2, "{}", done.log());
        for accepted in &done.accepted {
            let named = done
                .outcome
                .notices
                .iter()
                .filter(|message| message.contains(&accepted.path));
            assert_eq!(named.count(), 1);
        }
        let problem = done.outcome.problem.as_ref().unwrap();
        if log_fails_ms.is_some() {
            assert_eq!(problem.kind, ErrorType::Io);
            assert!(problem.message.contains("session log"), "{problem:?}");
            assert_eq!(status(&done), Outcome::RecordingFailed);
        } else {
            assert_eq!(problem.kind, ErrorType::Acquisition);
            assert_eq!(status(&done), Outcome::AcquisitionFailed);
        }
    }
}

#[test]
fn recovery_waits_for_each_counter_even_when_they_take_turns() {
    // The replacement starts near 370 ms. Its first report after history
    // covers only one camera, and the next covers the other.
    let done = play(&Story {
        requests_ms: vec![650, 1050],
        stop_ms: 1500,
        troubles: vec![Trouble::Lose {
            camera: 1,
            pulse: 70,
        }],
        replacements: vec![vec![Trouble::Alternating { ms: 100 }]],
        ..Story::default()
    });
    assert_eq!(done.outcome.problem, None, "{}", done.log());
    assert_eq!(rejections(&done), [RejectionReason::NotArmed]);
    assert_eq!(done.count("recovery-complete"), 1);
    assert_eq!(done.outcome.summary.saved_valid, 1);
}

#[test]
fn a_counter_that_never_covers_the_new_history_forces_another_recovery() {
    check_missing_reading(vec![Trouble::Unreadable {
        camera: 1,
        ms: 100,
        until_ms: 3000,
    }]);
}

#[test]
fn late_groups_cannot_excuse_missing_pulse_readings_during_recovery() {
    let done = check_missing_reading(vec![
        Trouble::SlowMessages { ms: 6 },
        Trouble::NoPulseReadings { ms: 0 },
    ]);
    let fault = done.events.iter().find(|event| matches!(&event.body,
        EventBody::RecoveryStarted(start) if start.fault.reason.starts_with("the pulse counter")
    )).unwrap();
    let elapsed = fault.monotonic_ns.0 - time_of(&done, "recovery-history-ready");
    let limit = LIMIT_MS * MS;
    assert!((limit..limit + 10 * MS).contains(&elapsed), "{elapsed}");
}

fn check_missing_reading(troubles: Vec<Trouble>) -> Done {
    let done = play(&Story {
        requests_ms: vec![1000, 1700],
        stop_ms: 2100,
        troubles: vec![Trouble::Lose {
            camera: 1,
            pulse: 70,
        }],
        replacements: vec![troubles, vec![]],
        ..Story::default()
    });
    assert_eq!(done.outcome.problem, None, "{}", done.log());
    assert_eq!(rejections(&done), [RejectionReason::NotArmed]);
    assert_eq!(done.count("recovery-started"), 2);
    assert_eq!(done.count("recovery-complete"), 1);
    assert_eq!(done.outcome.summary.saved_valid, 1);
    assert_eq!(done.accepted[0].acquisition, 3);
    done
}

/// The first ticket expires, then the acquisition dies during the second.
/// Both reservations still occupy the directory worker after the restart.
#[test]
fn recovery_waits_for_every_abandoned_filename_before_rearming() {
    let mut disk = vec![DiskTurn::PROMPT; 10];
    disk[0].before_ms = 550;
    disk[1].before_ms = 710;
    let done = play(&Story {
        requests_ms: vec![300, 400, 920, 1250],
        boundary_timeout_ms: 70,
        stop_ms: 1650,
        troubles: vec![Trouble::Dies { ms: 420 }],
        replacements: vec![vec![]],
        disk,
        ..Story::default()
    });
    let began = time_of(&done, "session-start");
    // The cameras start without waiting for the disk. Its answers arrive
    // near 850 ms and 1110 ms, after the history has filled.
    assert!(time_of(&done, "recovery-history-ready") < began + 850 * MS);
    assert!(time_of(&done, "recovery-complete") >= began + 1110 * MS);
    assert_eq!(
        rejections(&done),
        [
            RejectionReason::FilenameUnavailable,
            RejectionReason::ShuttingDown,
            RejectionReason::NotArmed,
        ],
        "{}",
        done.log()
    );
    assert_eq!(done.outcome.problem, None, "{}", done.log());
    assert_eq!(done.outcome.summary.saved_valid, 1);
    assert_eq!(done.accepted[0].acquisition, 2);
}

#[test]
fn a_stalled_filename_during_recovery_allows_stop_and_has_its_own_deadline() {
    let limit = crate::Limits::default().files.as_millis() as u64;
    for cancel in [true, false] {
        let done = play(&Story {
            requests_ms: vec![400, 920],
            stop_ms: if cancel { 1050 } else { limit + 2000 },
            troubles: vec![Trouble::Dies { ms: 420 }],
            replacements: vec![vec![]],
            disk_hangs_ms: Some(350),
            ..Story::default()
        });
        assert_eq!(done.count("recovery-history-ready"), 1);
        assert_eq!(done.count("recovery-complete"), 0);
        assert_eq!(done.count("acknowledgement"), 0);
        let replacement = done
            .events
            .iter()
            .filter(|event| event.acquisition_index.get() == 2);
        for event in replacement {
            match &event.body {
                EventBody::TriggerEligibility(state) => assert!(!state.eligible),
                EventBody::Lifecycle(state) => {
                    assert_ne!(state.state, cam_recorder_events::LifecycleState::Armed);
                }
                _ => {}
            }
        }
        if cancel {
            assert_eq!(done.count("recovery-cancelled"), 1);
            assert_eq!(done.outcome.problem, None);
        } else {
            let elapsed = time_of(&done, "recovery-failed") - time_of(&done, "recovery-restarting");
            assert!(
                (limit * MS..(limit + 100) * MS).contains(&elapsed),
                "{elapsed}"
            );
            let problem = done.outcome.problem.unwrap();
            assert_eq!(problem.kind, ErrorType::Timeout);
            assert!(problem.message.contains("filename"), "{problem:?}");
        }
    }
}

#[test]
fn an_expired_filename_wait_prevents_starting_a_second_replacement() {
    let limit = crate::Limits::default().files.as_millis() as u64;
    let done = play(&Story {
        requests_ms: vec![400],
        troubles: vec![Trouble::Dies { ms: 420 }],
        disk_hangs_ms: Some(350),
        replacements: vec![vec![Trouble::Dies { ms: 100 }], vec![]],
        // The first replacement starts the wait. The second opens in time,
        // but the recorder is suspended before it can request pulses.
        restart_pauses_ms: vec![0, limit],
        stop_ms: limit + 2000,
        ..Story::default()
    });
    assert_eq!(done.count("startup"), 3, "{}", done.log());
    assert_eq!(done.count("recovery-started"), 2);
    assert_eq!(done.count("recovery-complete"), 0);
    assert_eq!(done.count("recovery-failed"), 1);
    // Even a start immediately followed by a stop would count here.
    assert_eq!(done.starts, 0, "{}", done.log());
    let problem = done.outcome.problem.unwrap();
    assert_eq!(problem.kind, ErrorType::Timeout);
    assert!(problem.message.contains("filename"), "{problem:?}");
}

#[test]
fn an_unresponsive_writer_ends_recovery_despite_continuous_camera_messages() {
    let done = play(&Story {
        capacity: 1,
        requests_ms: vec![350, 900, 1500, 2100, 2800],
        stop_ms: 5000,
        troubles: vec![Trouble::Lose {
            camera: 1,
            pulse: 110,
        }],
        replacements: vec![vec![]],
        disk_hangs_ms: Some(375),
        ..Story::default()
    });
    assert_eq!(status(&done), Outcome::PublicationFailed);
    let problem = done.outcome.problem.unwrap();
    assert!(problem.message.contains("progress"), "{problem:?}");
    assert_eq!(done.outcome.unfinished.len(), 1);
}

#[test]
fn stopping_during_recovery_does_not_restart_the_writer_wait() {
    let done = play(&Story {
        capacity: 1,
        requests_ms: vec![350],
        stop_ms: 2050,
        troubles: vec![Trouble::Lose {
            camera: 1,
            pulse: 110,
        }],
        replacements: vec![vec![]],
        disk_hangs_ms: Some(375),
        ..Story::default()
    });
    assert_eq!(done.count("recovery-cancelled"), 1);
    assert_eq!(done.outcome.unfinished.len(), 1);
    let waited =
        time_of(&done, "shutdown-complete") - time_of(&done, "recovery-acquisition-stopped");
    assert!((2_000_000_000..2_002_000_000).contains(&waited), "{waited}");
}

#[test]
fn inspect_explains_a_recovery_with_only_proven_recordings() {
    let done = play(&Story {
        requests_ms: vec![300, 1030],
        stop_ms: 1450,
        troubles: vec![Trouble::Lose {
            camera: 1,
            pulse: 130,
        }],
        replacements: vec![vec![]],
        ..Story::default()
    });
    let text = done.report.text();
    assert_eq!(done.report.outcome(), RunOutcome::Explained, "{text}");
    assert_eq!(status(&done), Outcome::Ok);
    assert_eq!(done.report.count(RequestState::Valid), 2, "{text}");
    let mut events = done.events.iter();
    for (index, name) in [
        (1, "session-start"),
        (1, "startup"),
        (1, "capture-complete"),
        (1, "integrity-fault"),
        (1, "shutdown-requested"),
        (1, "recovery-started"),
        (1, "acquisition-stopped"),
        (1, "recovery-acquisition-stopped"),
        (1, "recovery-restarting"),
        (2, "startup"),
        (2, "hardware-configuration"),
        (2, "acknowledgement-startup"),
        (2, "lifecycle"),
        (2, "recovery-history-ready"),
        (2, "recovery-complete"),
        (2, "lifecycle"),
        (2, "trigger-eligibility"),
        (2, "acquisition-stopped"),
        (2, "shutdown-complete"),
    ] {
        assert!(
            events.any(|event| event.body.name() == name && event.acquisition_index.get() == index),
            "missing {name} in acquisition {index}"
        );
    }
    assert_eq!(done.count("session-start"), 1);
    assert_eq!(done.count("shutdown-complete"), 1);
}

fn status(done: &Done) -> Outcome {
    use cam_recorder_events::{RecordStatus, StatusStream};
    let mut status = RecordStatus::json(StatusStream::disabled(), StatusStream::disabled());
    for event in &done.events {
        status.event(event);
    }
    let EventBody::SessionStart(start) = &done.events[0].body else {
        unreachable!()
    };
    status.finished(Some(&start.run_directory), &done.outcome.recordings)
}

#[test]
fn faults_before_armed_keep_the_first_fault_and_all_attempts() {
    let done = play(&Story {
        troubles: vec![Trouble::Lose {
            camera: 1,
            pulse: 70,
        }],
        replacements: vec![
            vec![Trouble::Corrupt {
                camera: 0,
                pulse: 12,
            }],
            vec![],
        ],
        retries: 2,
        ..Story::default()
    });
    let event = |name| done.events.iter().find(|e| e.body.name() == name).unwrap();
    let first = event("recovery-started");
    let last = event("recovery-complete");
    let EventBody::RecoveryStarted(start) = &first.body else {
        unreachable!()
    };
    let EventBody::RecoveryComplete(end) = &last.body else {
        unreachable!()
    };
    assert_eq!(done.count("recovery-started"), 2);
    assert_eq!(done.count("recovery-retry"), 4);
    assert_eq!(done.count("recovery-complete"), 1);
    assert_eq!(end.episode.episode_attempts, 6);
    assert_eq!(end.episode.fault, start.fault);
    assert_eq!(
        end.episode.elapsed_ns,
        last.monotonic_ns.0 - first.monotonic_ns.0
    );
    assert_eq!(
        done.report.outcome(),
        RunOutcome::Explained,
        "{}",
        done.report.text()
    );
    assert_eq!(status(&done), Outcome::Ok);
}

#[test]
fn stopping_while_collecting_history_cancels_recovery() {
    for log_fails_ms in [None, Some(430)] {
        let done = play(&Story {
            troubles: vec![Trouble::Lose {
                camera: 1,
                pulse: 70,
            }],
            replacements: vec![vec![]],
            stop_ms: 450,
            log_fails_ms,
            ..Story::default()
        });
        assert_eq!(done.count("recovery-complete"), 0);
        assert_eq!(
            done.count("recovery-cancelled"),
            usize::from(log_fails_ms.is_none())
        );
        assert_eq!(
            done.count("recovery-failed"),
            usize::from(log_fails_ms.is_some())
        );
        assert_eq!(
            done.report.outcome(),
            RunOutcome::Explained,
            "{}",
            done.report.text()
        );
        assert_eq!(status(&done) == Outcome::Ok, log_fails_ms.is_none());
    }
}

/// The damaged group arrives at 460 ms. The stop takes another 10 ms, and
/// only the last counter report shows the loss since the reading at 400 ms.
fn cancel_before_final_counts() -> Story {
    Story {
        troubles: vec![
            Trouble::Corrupt {
                camera: 0,
                pulse: 90,
            },
            Trouble::BoardLoss { camera: 1, ms: 420 },
        ],
        replacements: vec![vec![]],
        stop_ms: 464,
        ..Story::default()
    }
}

#[test]
fn final_counts_still_judge_recordings_after_cancellation() {
    for with_recording in [false, true] {
        let mut story = cancel_before_final_counts();
        if with_recording {
            story.requests_ms.push(390);
        }
        let done = play(&story);
        let mut events = done.events.iter().map(|event| event.body.name());
        for expected in [
            "recovery-started",
            "recovery-cancelled",
            "integrity-fault",
            "acquisition-stopped",
        ] {
            assert!(
                events.any(|name| name == expected),
                "{expected}\n{}",
                done.log()
            );
        }
        assert_eq!(done.count("shutdown-requested"), 1);
        assert_eq!(done.count("recovery-restarting"), 0);
        assert_eq!(done.count("recovery-failed"), 0);
        assert_eq!(done.outcome.problem, None, "{}", done.log());
        assert_eq!(
            done.outcome.summary.saved_invalid,
            u64::from(with_recording)
        );
        assert_eq!(
            done.report.count(RequestState::Invalid),
            u64::from(with_recording)
        );
        let expected = if with_recording {
            cam_recorder_events::Outcome::CaptureInvalid
        } else {
            cam_recorder_events::Outcome::Ok
        };
        assert_eq!(status(&done), expected, "{}", done.log());
    }
}

#[test]
fn cancellation_cannot_hide_unsafe_outputs_or_an_unrecoverable_fault() {
    let mut story = cancel_before_final_counts();
    story.accused_ms = Some(466);
    let done = play(&story);
    assert_eq!(done.count("recovery-cancelled"), 1);
    let problem = done.outcome.problem.unwrap();
    assert_eq!(problem.kind, cam_recorder_events::ErrorType::Acquisition);
    assert_eq!(problem.message, "a synthetic fault");

    let mut story = cancel_before_final_counts();
    story.troubles.push(Trouble::Dies { ms: 454 });
    let done = play(&story);
    assert_eq!(done.count("recovery-cancelled"), 1);
    let problem = done.outcome.problem.unwrap();
    assert_eq!(problem.kind, cam_recorder_events::ErrorType::Hardware);
    assert!(problem.message.contains("outputs"), "{problem:?}");
}

#[test]
fn the_next_cameras_cannot_prove_a_window_after_process_loss() {
    let done = play(&Story {
        requests_ms: vec![400, 950],
        stop_ms: 1400,
        troubles: vec![
            Trouble::NoPulseReadings { ms: 0 },
            Trouble::Dies { ms: 460 },
        ],
        replacements: vec![vec![]],
        disk: vec![
            DiskTurn::PROMPT,
            DiskTurn {
                before_ms: 600,
                ..DiskTurn::PROMPT
            },
            DiskTurn::PROMPT,
        ],
        ..Story::default()
    });
    let text = done.report.text();
    assert_eq!(done.outcome.problem, None, "{text}");
    assert_eq!(done.report.outcome(), RunOutcome::Explained, "{text}");
    assert_eq!(done.report.count(RequestState::Valid), 1, "{text}");
    assert_eq!(done.report.count(RequestState::Invalid), 1, "{text}");
    for accepted in &done.accepted {
        let path = Path::new(&accepted.path);
        let (valid, _) = super::bench::pulses(path, accepted);
        assert_eq!(valid, Some(accepted.acquisition == 2));
    }
}

/// The transfers stay on time. Only taking the images from the driver gets later.
fn receipt_delays(delay_us: impl Fn(u64) -> u64) -> Vec<Trouble> {
    let mut delays = Vec::new();
    for pulse in 5..=42 {
        let us = delay_us(pulse - 4);
        for camera in 0..2 {
            delays.push(Trouble::Late { camera, pulse, us });
        }
    }
    delays
}

fn receipt_warnings(done: &Done) -> Vec<(u64, u64)> {
    done.events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::Notice(n) if n.message.contains("falling behind") => {
                Some((event.acquisition_index.get(), event.monotonic_ns.0))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn sustained_receipt_lag_warns_early_once_per_capture_without_invalidating_images() {
    let delayed = receipt_delays(|step| step * 1500);
    let mut first = delayed.clone();
    // Let this acquisition catch up, then force a fresh one.
    first.push(Trouble::Skip {
        camera: 1,
        pulse: 130,
    });
    let done = play(&Story {
        troubles: first,
        replacements: vec![delayed],
        stop_ms: 1900,
        requests_ms: vec![400, 1500],
        ..Story::default()
    });
    let warnings = receipt_warnings(&done);
    assert_eq!(warnings.len(), 2, "{}", done.log());
    assert_eq!((warnings[0].0, warnings[1].0), (1, 2));
    assert!(warnings[0].1 < time_of(&done, "session-start") + 300 * MS);
    assert_eq!(done.outcome.problem, None, "{}", done.log());
    assert_eq!(done.outcome.summary.saved_valid, 2, "{}", done.log());
}

#[test]
fn normal_timing_clock_skew_and_a_single_pause_do_not_warn_of_receipt_lag() {
    for troubles in [
        vec![],
        // A 14% difference is possible between these clocks.
        receipt_delays(|step| step * 700),
        receipt_delays(|_| 45_000),
        receipt_delays(|step| if step == 24 { 45_000 } else { 0 }),
        vec![Trouble::SlowMessages { ms: 40 }],
    ] {
        let done = play(&Story {
            troubles,
            replacements: vec![vec![]],
            ..Story::default()
        });
        assert_eq!(done.outcome.problem, None, "{}", done.log());
        assert!(receipt_warnings(&done).is_empty(), "{}", done.log());
    }
}

/// One image that came at once is enough to know the pulse of all later ones, however late
/// they come.
#[test]
fn images_that_all_come_later_from_some_time_on_do_not_cost_a_recording() {
    for us in [4000, 6000, 9000, 16_000] {
        let late = |camera| (10..=90).map(move |pulse| Trouble::Late { camera, pulse, us });
        let story = Story {
            requests_ms: vec![150],
            stop_ms: 700,
            troubles: (0..2).flat_map(late).collect(),
            ..Story::default()
        };
        let done = play(&story);
        check(&story, &done);
        assert_eq!(
            done.outcome.summary.saved_valid,
            1,
            "{us} us: {}",
            done.log()
        );
    }
}
