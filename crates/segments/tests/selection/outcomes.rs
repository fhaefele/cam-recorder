//! What a segment says about its frames.

use crate::rig::*;
use cam_recorder_events::{
    CorrespondenceFault, DeviceNanos, ErrorType, Fault, FaultEvidence, FrameIdSource, FrameSource,
    FrameStatus, ObservationFault,
};
use cam_recorder_model::SegmentWindow;
use cam_recorder_segments::*;
use cam_recorder_timing::PulseReading;
use std::time::{Duration, Instant};

const SKIPPED: &str = "imaWorx deliveries span different Frame Triggers: \
                       frames of cam-green came too late for their group";

fn incomplete_cause(outcome: &SegmentOutcome) -> &str {
    match outcome {
        SegmentOutcome::Incomplete { cause, .. } => cause,
        outcome => panic!("expected an incomplete segment, not {outcome:?}"),
    }
}

#[test]
fn the_end_decides_about_groups_that_no_later_group_proves() {
    let refuted = "imaWorx pulses and frames contradict each other: at least 8 Frame Triggers \
                   were generated, but camera cam-green delivered only 7 frames, and no timestamp \
                   shows why";
    let unknown = "Frame Trigger correspondence could not be confirmed: no pulse count";
    let short = "Frame Trigger correspondence could not be confirmed: \
                 every camera delivered one frame for each of 8 Frame Triggers";
    let agreed: fn(&mut Rig) -> bool = |rig| rig.end();
    let unread: fn(&mut Rig) -> bool = |rig| rig.end_unread();
    // The camera skipped a pulse that the timestamps do not show.
    let mismatch: fn(&mut Rig) -> bool = |rig| {
        rig.skipped[1] = 1;
        rig.end_after(8).is_some()
    };
    // The driver has delivered fewer frames than the program has got.
    let too_few: fn(&mut Rig) -> bool = |rig| {
        rig.silent[1] = 1;
        rig.end()
    };
    let impossible = "imaWorx pulses and frames contradict each other: 7 frames were received \
                      from camera cam-green, but only 6 were counted";
    // A group is still queued.
    let more: fn(&mut Rig) -> bool = |rig| rig.end_after(8).is_some();
    let cases = [
        (true, agreed, false, None),
        (true, mismatch, true, Some(refuted)),
        (true, unread, false, Some(unknown)),
        (true, more, false, Some(short)),
        (true, too_few, true, Some(impossible)),
        // The groups were compared while pulses ran. A pulse that was skipped later
        // does not concern them.
        (false, mismatch, true, None),
        (false, unread, false, None),
        (false, more, false, None),
        (false, too_few, true, Some(impossible)),
    ];
    for (last_is_late, end, is_fault, cause) in cases {
        let mut rig = Rig::new(2, 1, 1, 1);
        rig.groups(1);
        rig.trigger();
        if last_is_late {
            rig.delay_next();
        }
        rig.groups(1);
        rig.selector.stop();
        assert_eq!(end(&mut rig), is_fault);
        // The first counts decide, and a fault is reported once.
        if cause != Some(unknown) {
            assert!(!rig.end());
        }
        let (segment, outcome) = rig.publish();
        assert_eq!(outcome.failure_cause().as_deref(), cause);
        assert_eq!(outcome.is_valid(), cause.is_none());
        assert_eq!(frame_ids(&segment), [[1, 2], [1, 2]]);
    }
}

/// Frames after a fault are not used, but they were received. Counts without them
/// are wrong.
#[test]
fn every_received_frame_is_counted() {
    for lost_by_the_reading in [0, 1] {
        let mut rig = Rig::new(2, 1, 1, 1);
        rig.groups(1);
        let mut group = rig.next();
        group.frames[1] = None;
        fail(&mut group, 0, DamageKind::Corrupt);
        assert_eq!(rig.observe_group(group).faults.len(), 2);
        rig.groups(4);
        // The silent camera may have missed any number of pulses.
        rig.silent[1] += lost_by_the_reading;
        assert_eq!(rig.end(), lost_by_the_reading > 0);
    }
}

/// The capture goes on after the damaged image, whose time is wrong too.
#[test]
fn a_damaged_image_does_not_hide_that_the_next_time_went_back() {
    let mut rig = Rig::without_recovery(2, 0, 3, 1);
    rig.trigger();
    rig.groups(1);
    let mut group = rig.next();
    fail(&mut group, 0, DamageKind::Corrupt).timestamp_ns = Some(DeviceNanos(1));
    let _ = rig.observe_group(group);
    assert!(rig.selector.is_capturing());
    let mut group = rig.next();
    good(&mut group, 0).timestamp_ns = Some(DeviceNanos(2));
    let faults = rig.observe_group(group).faults;
    let went_back = "FG timestamp did not advance for cam-red";
    assert!(faults.iter().any(|fault| fault.reason.contains(went_back)));
    assert!(!rig.selector.is_capturing());
}

/// The readings while the pulses run belong to the same comparison as the end.
#[test]
fn a_pulse_count_that_was_lost_on_the_way_proves_nothing() {
    for (elapsed_s, proven) in [(0, true), (3600, false)] {
        let mut rig = Rig::new(2, 1, 1, 1);
        rig.groups(1);
        rig.trigger();
        rig.delay_next();
        rig.groups(1);
        let now = later(rig.host_now(), Duration::from_secs(elapsed_s));
        let reading = PulseReading {
            capture: rig.capture(),
            pulse_count: 7,
            began: now,
            ended: now,
        };
        let fault = rig.selector.read_pulses(reading).unwrap();
        let lost = "imaWorx Frame Triggers can no longer be counted: pulse count was not read for \
                    3600.0 s and may have wrapped more than once";
        let reason = fault.map(|fault| fault.reason);
        assert_eq!(reason.as_deref(), (!proven).then_some(lost));
        assert!(!rig.end());
        assert_eq!(rig.publish().1.is_valid(), proven);
    }
}

/// The second camera skips a pulse. Its frame numbers stay consecutive, and the
/// pairing check needs the next group to be sure.
#[test]
fn frames_of_another_pulse_are_taken_out_of_a_finished_window() {
    for (auto_recovery, state) in [(true, State::Recovering), (false, State::Stopping)] {
        let mut rig = match auto_recovery {
            true => Rig::new(2, 1, 1, 2),
            false => Rig::without_recovery(2, 1, 1, 2),
        };
        rig.groups(1);
        rig.trigger();
        rig.skipped[1] = 1;
        let observed = rig.observe();
        assert!(observed.window_complete && observed.faults.is_empty());
        assert_eq!(rig.hand_over().unwrap_err(), Waiting::ForPairing);
        let observed = rig.observe();
        let cameras = |red, green| [(camera_id(0), red), (camera_id(1), green)].into();
        let period = 20_000_000;
        assert_eq!(
            observed.faults,
            [Fault {
                reason: SKIPPED.into(),
                evidence: FaultEvidence::FrameTriggerCorrespondence(CorrespondenceFault {
                    corroborated_skips: vec![camera_id(1)],
                    frame_intervals_ns: cameras(period, 2 * period),
                    frame_period_ns: period as u64,
                    frame_ids: [(camera_id(0), Some(102)), (camera_id(1), Some(102))].into(),
                    frame_timestamps_ns: [
                        (camera_id(0), DeviceNanos(7_120_000_000)),
                        (camera_id(1), DeviceNanos(7_140_000_000)),
                    ]
                    .into(),
                }),
            }]
        );
        assert_eq!(rig.selector.state(), state);
        // It is reported once.
        assert_eq!(rig.observe(), Observed::default());

        let (segment, outcome) = rig.publish();
        assert_eq!(incomplete_cause(&outcome), SKIPPED);
        assert_eq!(frame_ids(&segment), [vec![1, 2], vec![1]]);
        assert!(segment.cameras()[0].accounting.missing_positions.is_empty());
        assert_eq!(segment.cameras()[1].accounting.missing_positions, [1]);
        drop(segment);
        assert_eq!(rig.ledger.groups(), 0);
    }
}

#[test]
fn an_unexplained_interval_keeps_both_transfer_times_without_naming_a_skip() {
    let mut rig = Rig::new(2, 1, 1, 2);
    rig.groups(1);
    rig.skipped.fill(1);
    assert!(rig.observe().faults.is_empty());
    let observed = rig.observe();
    let FaultEvidence::FrameTriggerCorrespondence(facts) = &observed.faults[0].evidence else {
        panic!("{observed:?}");
    };
    assert!(facts.corroborated_skips.is_empty());
    assert_eq!(facts.frame_intervals_ns.len(), 2);
    assert!(
        facts
            .frame_intervals_ns
            .values()
            .all(|&ns| ns == 40_000_000)
    );
    assert_eq!(facts.frame_timestamps_ns.len(), 2);
}

/// Positions count from the oldest pre-trigger frame.
#[test]
fn a_cut_segment_keeps_every_frame_before_the_cut() {
    let mut rig = Rig::new(2, 3, 3, 1);
    // The oldest group is no longer needed.
    rig.groups(4);
    rig.trigger();
    rig.groups(1);
    let mut group = rig.next();
    fail(&mut group, 1, DamageKind::Corrupt);
    assert_eq!(rig.observe_group(group).faults.len(), 1);
    let (segment, outcome) = rig.publish();
    assert!(matches!(outcome, SegmentOutcome::Incomplete { .. }));
    assert_eq!(frame_ids(&segment), [[2, 3, 4, 5], [2, 3, 4, 5]]);
}

#[test]
fn a_skip_after_a_segment_does_not_concern_it() {
    let mut rig = Rig::new(2, 1, 1, 2);
    rig.groups(1);
    rig.trigger();
    rig.groups(1);
    rig.skipped[1] = 1;
    let _ = rig.observe();
    assert_eq!(rig.observe().faults.len(), 1);
    // The audit confirms what the fault says.
    assert!(!rig.end());
    assert_eq!(rig.publish().1, SegmentOutcome::Valid);
}

/// A missing camera ends the use of the acquisition, whatever the session does
/// about faults and even if the pairing check has already given up.
#[test]
fn a_group_without_a_camera_is_never_part_of_a_segment() {
    for gap_before in [false, true] {
        let mut rig = Rig::without_recovery(2, 1, 4, 1);
        rig.groups(1);
        rig.trigger();
        rig.lose(0, u64::from(gap_before));
        let gaps = rig.observe().faults.len();
        assert_eq!(gaps, usize::from(gap_before));
        assert!(rig.selector.is_capturing());
        let mut group = rig.next();
        group.frames[1] = None;
        let reason = "no frame before the capture deadline from cam-green";
        let missing = Fault {
            reason: reason.into(),
            evidence: FaultEvidence::AcquisitionError {
                error_type: ErrorType::Timeout,
            },
        };
        assert_eq!(rig.observe_group(group).faults, [missing]);
        assert!(!rig.selector.is_capturing());
        let _ = rig.end();
        let (segment, outcome) = rig.publish();
        assert_eq!(incomplete_cause(&outcome), reason);
        let kept = segment.cameras().iter().map(|camera| camera.frames.len());
        // The other camera was on time. After a gap that is not known.
        assert_eq!(kept.collect::<Vec<_>>(), [3 - gaps, 2]);
    }
}

/// The pairing check names only the gap, but nothing can fill the hole.
#[test]
fn a_gap_and_a_missing_camera_in_one_group_end_the_capture() {
    let mut rig = Rig::without_recovery(2, 1, 4, 1);
    rig.groups(1);
    rig.trigger();
    rig.groups(1);
    rig.lose(0, 1);
    let mut group = rig.next();
    group.frames[1] = None;
    let observed = rig.observe_group(group);
    let reasons: Vec<_> = observed.faults.iter().map(|fault| &fault.reason).collect();
    let missing = "no frame before the capture deadline from cam-green";
    assert_eq!(reasons, [missing, "delivery identifier is not consecutive"]);
    assert!(!rig.selector.is_capturing());
    for _ in 0..10 {
        let _ = rig.observe();
        assert_eq!(rig.ledger.groups(), 2);
    }
    assert!(!rig.end());
    let (segment, outcome) = rig.publish();
    assert_eq!(incomplete_cause(&outcome), missing);
    for fault in observed.faults {
        assert!(
            outcome
                .losses()
                .any(|loss| *loss == Loss::Integrity(fault.clone()))
        );
    }
    assert_eq!(frame_ids(&segment), [[1, 2], [1, 2]]);
}

/// After a gap nothing can be said about the pairing any more, so a skipped
/// pulse is not found. The recording must not look as if only one frame is lost.
#[test]
fn a_recording_with_a_gap_says_that_later_pairing_is_not_proven() {
    let mut rig = Rig::without_recovery(2, 1, 5, 1);
    rig.groups(1);
    rig.trigger();
    rig.groups(1);
    rig.lose(1, 1);
    assert_eq!(rig.observe().faults.len(), 1);
    rig.skipped[0] = 3;
    rig.groups(3);
    // After a gap nobody expects the counts to agree.
    assert!(!rig.end());
    let losses = loss_texts(&rig.publish().1);
    assert!(losses[0].starts_with("kind=dropped_frame"));
    assert_eq!(
        losses[1..],
        ["Frame Trigger correspondence is not proven from position 2 on"]
    );
}

/// A frame that never came may have no time of its transfer.
#[test]
fn a_lost_frame_does_not_end_the_window_if_its_time_is_unknown() {
    for timestamp_is_known in [true, false] {
        let mut rig = Rig::without_recovery(2, 1, 3, 1);
        rig.groups(1);
        rig.trigger();
        let mut group = rig.next();
        let frame = fail(&mut group, 1, DamageKind::Dropped);
        if !timestamp_is_known {
            frame.timestamp_ns = None;
        }
        let faults = rig.observe_group(group).faults;
        assert_eq!(faults, [observation(1, 101, 102, FrameStatus::Dropped)]);
        rig.groups(2);
        let (segment, outcome) = rig.publish();
        assert!(matches!(outcome, SegmentOutcome::Invalid { .. }));
        assert_eq!(frame_ids(&segment), [[1, 2, 3, 4], [1, 2, 3, 4]]);
        let mut losses = outcome.losses();
        assert!(matches!(losses.next(), Some(Loss::Reported { .. })));
        let doubt = losses.next().map(ToString::to_string);
        let unproven = "Frame Trigger correspondence is not proven from position 1 on";
        assert_eq!(doubt.as_deref(), (!timestamp_is_known).then_some(unproven));
    }
}

/// The driver may tell nothing about it but that it failed. That is still another problem
/// than a camera that delivers nothing.
#[test]
fn a_failed_frame_may_have_neither_a_number_nor_a_time() {
    let mut rig = Rig::without_recovery(2, 0, 4, 1);
    rig.groups(1);
    rig.trigger();
    rig.groups(1);
    let mut group = rig.next();
    let failed = fail(&mut group, 1, DamageKind::FailedBuffer);
    (failed.frame_id, failed.timestamp_ns, failed.received_ns) = (None, None, None);
    let mut expected = observation(1, 102, 0, FrameStatus::FailedBuffer);
    if let FaultEvidence::FailedObservation(failed) = &mut expected.evidence {
        failed.frame_id = None;
    }
    assert_eq!(rig.observe_group(group).faults, [expected]);
    assert!(rig.selector.is_capturing());
    // The next number follows the missing one, so only a later gap is one.
    rig.groups(1);
    rig.lose(1, 1);
    let gap = observation(1, 104, 106, FrameStatus::Accepted);
    assert_eq!(rig.observe().faults, [gap]);
    assert!(!rig.end());

    let (segment, outcome) = rig.publish();
    let prefix = "source=framegrabber_sdk; camera=cam-green; expected_position";
    assert_eq!(
        loss_texts(&outcome),
        [
            format!("kind=failed_buffer; {prefix}=1"),
            format!(
                "kind=dropped_frame; {prefix}=3; expected_frame_id=105; previous_frame_id=104; \
                 next_frame_id=106; reported_by_transport=False"
            ),
            "Frame Trigger correspondence is not proven from position 1 on".into(),
        ]
    );
    assert_eq!(segment.cameras()[1].accounting.incomplete, 1);
    assert_eq!(segment.cameras()[1].accounting.missing_positions, [1]);
}

/// A lost frame after an image without a number is still found, in the faults and in the
/// losses.
#[test]
fn a_gap_directly_after_a_frame_without_a_number_is_found() {
    let mut rig = Rig::without_recovery(1, 0, 3, 1);
    rig.groups(1);
    rig.trigger();
    rig.groups(1);
    let mut group = rig.next();
    fail(&mut group, 0, DamageKind::Corrupt).frame_id = None;
    assert_eq!(rig.observe_group(group).faults.len(), 1);
    rig.lose(0, 1);
    let gap = observation(0, 102, 105, FrameStatus::Accepted);
    assert_eq!(rig.observe().faults, [gap]);
    let outcome = rig.publish().1;
    let mut skipped = outcome.losses().filter_map(|loss| match loss {
        Loss::Skipped {
            position, frame_id, ..
        } => Some((*position, *frame_id)),
        _ => None,
    });
    assert_eq!(skipped.next(), Some((2, 104)));
    assert_eq!(skipped.next(), None);
}

/// An undamaged frame without a time cannot be paired, so the window ends.
#[test]
fn an_image_without_a_time_ends_the_window() {
    let mut rig = Rig::without_recovery(2, 1, 3, 1);
    rig.groups(1);
    rig.trigger();
    let mut group = rig.next();
    good(&mut group, 1).timestamp_ns = None;
    assert_eq!(rig.observe_group(group).faults.len(), 1);
    assert!(!rig.selector.is_capturing());
    assert!(matches!(rig.publish().1, SegmentOutcome::Incomplete { .. }));
}

/// The pairing check names one cause per group and none after its first fault, but
/// an image that cannot be paired must never go unnoticed.
#[test]
fn an_image_without_a_usable_time_is_reported_next_to_other_faults() {
    type Change = fn(&mut Rig, &mut Group<Image>);
    let without_time = "imaWorx cannot verify Frame Trigger correspondence: \
                        missing FG timestamp for cam-green";
    let went_back = "imaWorx cannot verify Frame Trigger correspondence: \
                     FG timestamp did not advance for cam-green";
    let damaged = "failed frame observation";
    let gap = "delivery identifier is not consecutive";
    fn lose_red(_: &mut Rig, group: &mut Group<Image>) {
        fail(group, 0, DamageKind::Dropped).timestamp_ns = None;
    }
    fn turn_back(_: &mut Rig, group: &mut Group<Image>) {
        let time = &mut good(group, 1).timestamp_ns;
        let periods = 3 * 20_000_000;
        *time = time.map(|DeviceNanos(ns)| DeviceNanos(ns - periods));
    }
    let cases: [(Change, &[&str]); 7] = [
        (turn_back, &[went_back]),
        // The same time as before.
        (
            |_, group| {
                let time = &mut good(group, 1).timestamp_ns;
                *time = time.map(|DeviceNanos(ns)| DeviceNanos(ns - 20_000_000));
            },
            &[went_back],
        ),
        (
            |rig, group| {
                lose_red(rig, group);
                turn_back(rig, group);
            },
            &[went_back, damaged],
        ),
        (
            |rig, group| {
                lose_red(rig, group);
                good(group, 1).timestamp_ns = Some(DeviceNanos(0));
            },
            &[without_time, damaged],
        ),
        (
            |_, group| {
                let frame = good(group, 1);
                frame.frame_id += 1;
                frame.timestamp_ns = None;
            },
            &[without_time, gap],
        ),
        (
            |rig, group| {
                good(group, 1).frame_id += 1;
                turn_back(rig, group);
            },
            &[went_back, gap],
        ),
        // The clock is compared with the last known time.
        (
            |rig, group| {
                fail(group, 1, DamageKind::Dropped).timestamp_ns = None;
                let next = rig.next();
                let lost = std::mem::replace(group, next);
                assert_eq!(rig.observe_group(lost).faults.len(), 1);
                assert!(rig.selector.is_capturing());
                turn_back(rig, group);
            },
            &[went_back],
        ),
    ];
    for (change, expected) in cases {
        let mut rig = Rig::without_recovery(2, 1, 6, 1);
        rig.groups(1);
        rig.trigger();
        rig.groups(1);
        let mut group = rig.next();
        change(&mut rig, &mut group);
        let faults = rig.observe_group(group).faults;
        let reasons: Vec<_> = faults.iter().map(|fault| fault.reason.as_str()).collect();
        assert_eq!(reasons, expected);
        assert!(!rig.selector.is_capturing());
        let _ = rig.end();
        let (_, outcome) = rig.publish();
        assert_eq!(incomplete_cause(&outcome), expected[0]);
        for fault in faults {
            assert!(
                outcome
                    .losses()
                    .any(|loss| *loss == Loss::Integrity(fault.clone()))
            );
        }
    }
}

/// Every frame of the longest window is lost, and each has a loss and a fault.
/// Comparing them with each other would take minutes.
#[test]
fn a_long_window_of_lost_frames_is_judged_quickly() {
    let mut rig = Rig::without_recovery(2, 0, SegmentWindow::MAX_FRAMES, 1);
    rig.groups(1);
    rig.trigger();
    let start = Instant::now();
    for _ in 0..SegmentWindow::MAX_FRAMES {
        let mut group = rig.next();
        for camera in 0..2 {
            fail(&mut group, camera, DamageKind::Corrupt);
        }
        assert_eq!(rig.observe_group(group).faults.len(), 2);
    }
    let observed = start.elapsed();
    let handoff = rig.hand_over().unwrap();
    let handed_over = start.elapsed();
    let written = &handoff.provisional_outcome;
    let cleared = rig.selector.clear_for_publication(handoff.slot, written);
    let end = start.elapsed();
    println!("groups {observed:?}, handoff until {handed_over:?}, clearance until {end:?}");
    assert_eq!(cleared.unwrap().outcome().losses().count(), 200_000);
    assert!(end < Duration::from_secs(30), "{end:?}");
}

#[test]
fn a_fault_from_outside_concerns_unpublished_segments_from_its_group_on() {
    let mut rig = Rig::new(2, 0, 1, 3);
    for _ in 0..3 {
        rig.trigger();
        rig.groups(1);
    }
    let first = rig.publish().1;
    let second = rig.hand_over().unwrap();
    assert_eq!(second.provisional_outcome, SegmentOutcome::Valid);
    // The segments are the groups 5, 6 and 7.
    let error = "transport fault evidence increased";
    rig.fault(error, 7, AfterFault::Recover);
    let clear = |rig: &Rig, slot, outcome| rig.selector.clear_for_publication(slot, outcome);
    let clearance = clear(&rig, second.slot, &second.provisional_outcome).unwrap();
    // The same fault was noticed earlier than it seemed.
    rig.fault(error, 6, AfterFault::Recover);
    let slot = clearance.into_slot();
    let NotCleared::Changed { slot, outcome } =
        clear(&rig, slot, &second.provisional_outcome).unwrap_err()
    else {
        panic!("the outcome is known");
    };
    assert!(clear(&rig, slot, &outcome).is_ok());

    let third = rig.publish().1;
    assert_eq!(first, SegmentOutcome::Valid);
    for outcome in [outcome, third] {
        assert_eq!(
            loss_texts(&outcome),
            [concat!(
                r#"acquisition-integrity: {"error_type":"hardware","#,
                r#""kind":"acquisition-error","reason":"transport fault evidence increased"}"#
            )]
        );
        assert!(matches!(outcome, SegmentOutcome::Invalid { .. }));
    }
}

fn observation(camera: usize, previous: u64, frame: u64, status: FrameStatus) -> Fault {
    let observation = ObservationFault {
        camera_id: camera_id(camera),
        previous_frame_id: Some(previous),
        frame_id: Some(frame),
        source: FrameSource::FramegrabberSdk,
        frame_id_source: FrameIdSource::SdkDmaNumber,
        error_code: None,
        error_description: None,
        status: status.clone(),
    };
    match status {
        FrameStatus::Accepted => Fault {
            reason: "delivery identifier is not consecutive".into(),
            evidence: FaultEvidence::DeliveryIdDiscontinuity(observation),
        },
        _ => Fault {
            reason: "failed frame observation".into(),
            evidence: FaultEvidence::FailedObservation(observation),
        },
    }
}

/// Without recovery the window is finished, and every loss is listed once.
#[test]
fn losses_are_listed_with_their_position() {
    let mut rig = Rig::without_recovery(2, 0, 4, 1);
    rig.groups(1);
    rig.trigger();

    // The second camera loses its frame 102 without a report.
    rig.lose(1, 1);
    let gap = observation(1, 101, 103, FrameStatus::Accepted);
    assert_eq!(rig.observe().faults, [gap]);

    // The first one reports a damaged frame and a lost one.
    for (kind, id, status) in [
        (DamageKind::Corrupt, 103, FrameStatus::Corrupt),
        (DamageKind::Dropped, 104, FrameStatus::Dropped),
    ] {
        let mut group = rig.next();
        fail(&mut group, 0, kind);
        let faults = rig.observe_group(group).faults;
        assert_eq!(faults, [observation(0, id - 1, id, status)]);
    }

    // It also starts to count again.
    let mut group = rig.next();
    good(&mut group, 0).frame_id = 1;
    assert!(rig.observe_group(group).window_complete);

    let (segment, outcome) = rig.publish();
    let prefix = "source=framegrabber_sdk; camera=cam-";
    assert_eq!(
        loss_texts(&outcome),
        [
            format!("kind=corrupt_frame; {prefix}red; expected_position=1; frame_id=103"),
            format!(
                "kind=dropped_frame; {prefix}red; expected_position=2; frame_id=104; \
                 reported_by_transport=True"
            ),
            format!(
                "kind=counter_mismatch; {prefix}red; previous_frame_id=104; next_frame_id=1; \
                 counter_name=sdk_dma_number_sequence; expected_count=105; actual_count=1"
            ),
            format!(
                "kind=dropped_frame; {prefix}green; expected_position=0; expected_frame_id=102; \
                 previous_frame_id=101; next_frame_id=103; reported_by_transport=False"
            ),
            "Frame Trigger correspondence is not proven from position 0 on".into(),
        ]
    );
    assert_eq!(outcome.failure_cause().unwrap(), loss_texts(&outcome)[0]);
    let accounting = &segment.cameras()[0].accounting;
    assert_eq!(accounting.missing_positions, [1, 2]);
    assert_eq!(
        (
            accounting.expected,
            accounting.observed,
            accounting.accepted
        ),
        (4, 4, 2)
    );
    assert_eq!((accounting.corrupt, accounting.dropped), (1, 1));
}

/// The gap belongs to the newest group, although the fault begins with an older
/// one that is not proven.
#[test]
fn a_gap_after_a_late_frame_is_reported_with_its_own_identifiers() {
    let mut rig = Rig::without_recovery(2, 0, 4, 1);
    rig.groups(1);
    rig.trigger();
    rig.delays[0].extend([60, 52]);
    rig.groups(1);
    rig.lose(1, 1);
    let gap = observation(1, 102, 104, FrameStatus::Accepted);
    assert_eq!(rig.observe().faults, [gap]);
}

/// The first damaged frame is listed with its position. The second one also shows
/// another pulse and is taken away, so only the fault tells about it.
#[test]
fn a_damaged_frame_that_is_not_kept_is_listed_as_a_fault() {
    let mut rig = Rig::without_recovery(2, 0, 4, 1);
    rig.groups(1);
    rig.trigger();
    for skipped in [0, 1] {
        rig.skipped[1] = skipped;
        let mut group = rig.next();
        fail(&mut group, 1, DamageKind::Corrupt);
        assert_eq!(rig.observe_group(group).faults.len(), 1);
    }
    assert_eq!(rig.observe().faults.len(), 1);
    let (_, outcome) = rig.publish();
    let losses: Vec<_> = outcome.losses().collect();
    let [
        Loss::Reported {
            frame_id: Some(102),
            ..
        },
        Loss::Integrity(second),
        Loss::Integrity(_),
        Loss::CaptureEnded { .. },
    ] = losses[..]
    else {
        panic!("{losses:?}");
    };
    assert_eq!(*second, observation(1, 102, 103, FrameStatus::Corrupt));
}

/// With recovery the faulty group is not kept.
#[test]
fn a_loss_ends_the_segment_before_a_recovery() {
    for damaged in [false, true] {
        let mut rig = Rig::new(2, 1, 2, 1);
        rig.groups(1);
        rig.trigger();
        rig.groups(1);
        rig.lose(1, u64::from(!damaged));
        let mut group = rig.next();
        if damaged {
            let failed = fail(&mut group, 1, DamageKind::FailedBuffer);
            failed.damage.error_code = Some(-2070);
            failed.damage.error_description = Some("no transfer".into());
        }
        let observed = rig.observe_group(group);
        assert!(observed.window_complete);
        let [fault] = &observed.faults[..] else {
            panic!("{observed:?}");
        };
        if damaged {
            let FaultEvidence::FailedObservation(failed) = &fault.evidence else {
                panic!("{fault:?}");
            };
            assert_eq!(failed.error_code, Some(-2070));
            assert_eq!(failed.error_description.as_deref(), Some("no transfer"));
        }
        let (segment, outcome) = rig.publish();
        assert_eq!(incomplete_cause(&outcome), fault.reason);
        assert_eq!(frame_ids(&segment), [[1, 2], [1, 2]]);
        assert_eq!(outcome.losses().count(), 2);
    }
}

#[test]
fn a_gap_at_the_trigger_frame_is_one_lost_frame() {
    let mut rig = Rig::without_recovery(2, 0, 1, 1);
    rig.groups(1);
    rig.trigger();
    rig.lose(1, 1);
    let _ = rig.observe();
    let (segment, outcome) = rig.publish();
    let [
        Loss::Skipped {
            position: 0,
            frame_id: 102,
            ..
        },
        Loss::Correspondence(_),
    ] = outcome.losses().collect::<Vec<_>>()[..]
    else {
        panic!("{outcome:?}");
    };
    assert!(matches!(outcome, SegmentOutcome::Invalid { .. }));
    assert_eq!(frame_ids(&segment), [[2], [3]]);
}

#[test]
fn a_jump_is_a_loss_up_to_4096_frames() {
    for (jump, kinds) in [
        (4096, vec!["kind=dropped_frame"; 4096]),
        (4097, vec!["kind=counter_mismatch"]),
    ] {
        let mut rig = Rig::without_recovery(1, 1, 1, 1);
        rig.groups(1);
        rig.trigger();
        rig.lose(0, jump);
        let _ = rig.observe();
        let (_, outcome) = rig.publish();
        let losses = loss_texts(&outcome);
        // The last one says that the pairing is not proven.
        assert_eq!(losses.len(), kinds.len() + 1);
        let mut pairs = losses.iter().zip(kinds);
        assert!(pairs.all(|(loss, kind)| loss.starts_with(kind)));
        assert!(matches!(outcome, SegmentOutcome::Invalid { .. }));
    }
}

/// The limit is for all gaps of a camera in the window together.
#[test]
fn a_second_gap_is_listed_only_as_far_as_the_first_one_leaves_room() {
    for (second, skipped, broken) in [(1096, 4096, 0), (1097, 3000, 1)] {
        let mut rig = Rig::without_recovery(1, 0, 2, 1);
        rig.groups(1);
        rig.trigger();
        for lost in [3000, second] {
            rig.lose(0, lost);
            assert_eq!(rig.observe().faults.len(), 1);
        }
        let outcome = rig.publish().1;
        let count = |kind: fn(&&Loss) -> bool| outcome.losses().filter(kind).count();
        assert_eq!(count(|loss| matches!(loss, Loss::Skipped { .. })), skipped);
        let is_broken = |loss: &&Loss| matches!(loss, Loss::BrokenSequence { .. });
        assert_eq!(count(is_broken), broken);
    }
}

#[test]
fn a_failed_acknowledgement_makes_the_segment_invalid() {
    let cases = [
        (Some("no readback"), None, "no readback"),
        (None, Some("stuck"), "stuck"),
        (Some("no readback"), Some("stuck"), "no readback; stuck"),
        (Some("stuck"), Some("stuck"), "stuck"),
    ];
    for (high, low, text) in cases {
        let mut rig = Rig::new(2, 1, 1, 1);
        rig.groups(1);
        let ticket = rig.admit();
        let commitment = rig.commitment();
        rig.selector.commit(ticket, commitment).unwrap();
        let (high, low) = (rig.switch(high), rig.switch(low));
        rig.selector.acknowledged_high(high).unwrap();
        rig.selector.acknowledged_low(low).unwrap();
        rig.groups(1);
        let (segment, outcome) = rig.publish();
        assert_eq!(frame_ids(&segment), [[1, 2], [1, 2]]);
        assert_eq!(
            loss_texts(&outcome),
            [format!("Recording Trigger Acknowledgement failed: {text}")]
        );
    }
}

/// Without any group there is nothing to prove, but wrong counts are still listed.
#[test]
fn a_segment_without_frames_is_only_incomplete() {
    for counts_are_wrong in [false, true] {
        let mut rig = Rig::new(2, 0, 1, 1);
        rig.groups(1);
        rig.trigger();
        if counts_are_wrong {
            rig.skipped[1] = 1;
            assert!(rig.end());
        } else {
            assert!(!rig.end_unread());
        }
        let (segment, outcome) = rig.publish();
        assert_eq!(frame_ids(&segment), [[0; 0]; 2]);
        let cause = "acquisition stopped before the segment was complete";
        assert_eq!(incomplete_cause(&outcome), cause);
        let mut losses = loss_texts(&outcome);
        assert_eq!(losses.pop(), Some(format!("capture incomplete: {cause}")));
        assert_eq!(losses.len(), usize::from(counts_are_wrong));
        assert!(losses.iter().all(|loss| loss.starts_with(CONTRADICTION)));
    }
}

/// A capture that ends early keeps what it has.
#[test]
fn an_unfinished_window_is_incomplete() {
    let stopped = "acquisition stopped before the segment was complete";
    for (reason, cause) in [(None, stopped), (Some("cable"), "cable")] {
        let mut rig = Rig::new(2, 1, 5, 1);
        rig.groups(1);
        rig.trigger();
        rig.groups(1);
        // The last kept group is proven only by one that is not kept.
        rig.delay_next();
        rig.groups(1);
        if let Some(reason) = reason {
            rig.fault(reason, 7, AfterFault::Stop);
            assert_eq!(rig.hand_over().unwrap_err(), Waiting::ForPairing);
            rig.groups(1);
        } else {
            assert!(!rig.end());
        }
        let (segment, outcome) = rig.publish();
        assert_eq!([rig.ledger.live(0), rig.ledger.live(1)], [3, 3]);
        assert_eq!(incomplete_cause(&outcome), cause);
        let losses = loss_texts(&outcome);
        assert_eq!(losses.len(), 1 + usize::from(reason.is_some()));
        assert_eq!(losses.last(), Some(&format!("capture incomplete: {cause}")));
        for camera in segment.cameras() {
            assert_eq!(camera.frames.len(), 3);
            assert_eq!(camera.accounting.missing_positions, [3, 4, 5]);
        }
        drop(segment);
        assert_eq!(rig.ledger.groups(), 0);
    }
}
