//! What a segment says about its frames.

use crate::rig::*;
use cam_recorder_events::{
    Fault, FaultEvidence, FrameIdSource, FrameSource, FrameStatus, ObservationFault,
};
use cam_recorder_segments::*;

fn incomplete_cause(segment: &Segment<Image>) -> &str {
    match &segment.outcome {
        SegmentOutcome::Incomplete { cause, .. } => cause,
        outcome => panic!("expected an incomplete segment, not {outcome:?}"),
    }
}

#[test]
fn a_segment_waits_until_its_last_group_is_confirmed() {
    let mut rig = Rig::new(2, 1, 1, 2);
    rig.groups(1);
    rig.trigger();
    rig.observe();
    assert_eq!(rig.selector.hand_over().unwrap_err(), Waiting::ForPairing);
    assert_eq!(rig.selector.capacity().outstanding_segments, 1);

    // Recording goes on in the meantime.
    rig.observe();
    rig.trigger();
    rig.selector.confirm_groups(2);
    assert_eq!(rig.segment().outcome, SegmentOutcome::Valid);
    rig.observe();
    assert_eq!(rig.selector.hand_over().unwrap_err(), Waiting::ForPairing);
    rig.selector.confirm_groups(4);
    assert_eq!(rig.segment().outcome, SegmentOutcome::Valid);
}

#[test]
fn the_audit_decides_about_groups_that_no_later_group_confirms() {
    let refuted = "Frame Trigger correspondence is refuted: 5 pulses, 4 frames";
    let unknown = "Frame Trigger correspondence could not be confirmed: no pulse count";
    let mismatch = || Audit::Mismatch("5 pulses, 4 frames".into());
    let inconclusive = || Audit::Inconclusive("no pulse count".into());
    let cases = [
        (1, Audit::Agreed, None),
        (1, mismatch(), Some(refuted)),
        (1, inconclusive(), Some(unknown)),
        // The groups were confirmed, but the segment is still here.
        (2, mismatch(), Some(refuted)),
        (2, inconclusive(), None),
    ];
    for (confirmed, audit, cause) in cases {
        let mut rig = Rig::new(2, 1, 1, 1);
        rig.observe();
        rig.trigger();
        rig.observe();
        rig.selector.confirm_groups(confirmed);
        rig.selector.stop();
        rig.selector.end_acquisition(audit.clone());
        rig.selector.end_acquisition(Audit::Agreed);
        let segment = rig.segment();
        assert_eq!(
            segment.outcome.failure_cause().as_deref(),
            cause,
            "{audit:?}"
        );
        assert_eq!(segment.outcome.is_valid(), cause.is_none());
        assert_eq!(frame_ids(&segment), [[1, 2], [1, 2]]);
    }
}

/// The second camera skips a pulse. Its frame numbers stay consecutive, and the
/// pairing check needs the next group to be sure.
#[test]
fn frames_of_another_pulse_are_taken_out_of_a_finished_window() {
    let mut rig = Rig::new(2, 1, 1, 2);
    rig.groups(1);
    rig.trigger();
    assert_eq!(rig.observe(), Observed::WindowComplete);
    rig.observe();
    let reason = "imaWorx deliveries span different Frame Triggers";
    let extent = Extent::Pairing {
        first_group: 1,
        on_time: vec![vec![true, false], vec![true, false]],
    };
    rig.selector
        .fault(fault(reason), extent, AfterFault::Recover);

    let segment = rig.segment();
    assert_eq!(incomplete_cause(&segment), reason);
    assert_eq!(frame_ids(&segment), [vec![1, 2], vec![1]]);
    assert!(segment.cameras[0].accounting.missing_positions.is_empty());
    assert_eq!(segment.cameras[1].accounting.missing_positions, [1]);
    drop(segment);
    assert!(rig.ledger.is_empty());
}

#[test]
fn a_fault_after_a_confirmed_window_does_not_concern_it() {
    let mut rig = Rig::new(2, 1, 1, 2);
    rig.groups(1);
    rig.trigger();
    rig.observe();
    let extent = Extent::Pairing {
        first_group: 2,
        on_time: vec![vec![true, false]],
    };
    rig.observe();
    rig.selector
        .fault(fault("skipped"), extent, AfterFault::Recover);
    rig.selector
        .end_acquisition(Audit::Mismatch("4 to 3".into()));
    assert_eq!(rig.segment().outcome, SegmentOutcome::Valid);
}

#[test]
fn a_fault_of_unknown_extent_concerns_every_segment_that_is_still_here() {
    let mut rig = Rig::new(2, 0, 1, 3);
    rig.groups(1);
    for _ in 0..2 {
        rig.trigger();
        rig.groups(1);
    }
    let first = rig.segment();
    let error = fault("transport fault evidence increased");
    rig.selector
        .fault(error, Extent::Unknown, AfterFault::Recover);
    let second = rig.segment();
    assert_eq!(first.outcome, SegmentOutcome::Valid);
    assert_eq!(
        loss_texts(&second),
        [concat!(
            r#"acquisition-integrity: {"error_type":"acquisition","#,
            r#""kind":"acquisition-error","reason":"transport fault evidence increased"}"#
        )]
    );
    assert_eq!(frame_ids(&second), [[3], [3]]);
}

fn failed_observation(camera: usize, previous: u64, frame: u64, status: FrameStatus) -> Fault {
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

/// Without recovery the window is finished, and the loss is listed once.
#[test]
fn losses_are_listed_with_their_position() {
    let mut rig = Rig::new(2, 0, 4, 1);
    rig.groups(1);
    rig.trigger();

    // The second camera loses its frame 2 without a report.
    rig.skipped[1] = 1;
    rig.observe();
    let gap = failed_observation(1, 1, 3, FrameStatus::Accepted);
    let extent = Extent::From { group: 1 };
    rig.selector.fault(gap, extent, AfterFault::FinishThenStop);

    // The first one reports a damaged frame and a lost one without a number.
    let mut group = rig.next();
    group.frames[0] = lost(LossKind::Corrupt, Some(3), 3000);
    rig.selector.observe(group).unwrap();
    let damaged = failed_observation(0, 2, 3, FrameStatus::Corrupt);
    let extent = Extent::From { group: 2 };
    rig.selector
        .fault(damaged, extent, AfterFault::FinishThenStop);
    let mut group = rig.next();
    group.frames[0] = lost(LossKind::Dropped, None, 4000);
    group.frames[1].received_ns.0 = 4000;
    rig.selector.observe(group).unwrap();

    // It also starts to count again.
    let mut group = rig.next();
    group.frames[1].received_ns.0 = 5000;
    group.frames[0].received_ns.0 = 5000;
    let Delivery::Accepted { frame_id, .. } = &mut group.frames[0].delivery else {
        unreachable!()
    };
    *frame_id = 1;
    rig.selector.observe(group).unwrap();
    rig.selector.end_acquisition(Audit::Agreed);

    let segment = rig.segment();
    let prefix = "source=framegrabber_sdk; camera=cam-";
    assert_eq!(
        loss_texts(&segment),
        [
            format!("kind=corrupt_frame; {prefix}red; expected_position=1; frame_id=3"),
            format!(
                "kind=dropped_frame; {prefix}red; expected_position=2; reported_by_transport=True"
            ),
            format!(
                "kind=counter_mismatch; {prefix}red; previous_frame_id=3; next_frame_id=1; \
                 counter_name=sdk_dma_number_sequence; expected_count=5; actual_count=1"
            ),
            format!(
                "kind=dropped_frame; {prefix}green; expected_position=0; expected_frame_id=2; \
                 previous_frame_id=1; next_frame_id=3; reported_by_transport=False"
            ),
        ]
    );
    assert_eq!(
        segment.outcome.failure_cause().unwrap(),
        loss_texts(&segment)[0]
    );
    let accounting = &segment.cameras[0].accounting;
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

/// The gap is known to the pairing check, so the segment does not have to wait
/// for the audit.
#[test]
fn a_gap_at_the_trigger_frame_is_one_lost_frame() {
    let mut rig = Rig::new(2, 0, 1, 1);
    rig.groups(1);
    rig.trigger();
    rig.skipped[1] = 1;
    rig.observe();
    let gap = failed_observation(1, 1, 3, FrameStatus::Accepted);
    let extent = Extent::Pairing {
        first_group: 1,
        on_time: vec![vec![true, false]],
    };
    rig.selector.fault(gap, extent, AfterFault::FinishThenStop);
    let segment = rig.segment();
    let [
        Loss::Skipped {
            position: 0,
            frame_id: 2,
            ..
        },
    ] = segment.outcome.losses().collect::<Vec<_>>()[..]
    else {
        panic!("{:?}", segment.outcome);
    };
    assert!(matches!(segment.outcome, SegmentOutcome::Invalid { .. }));
    assert_eq!(frame_ids(&segment), [[2], [3]]);
}

#[test]
fn the_widest_extent_of_a_repeated_fault_counts() {
    let mut rig = Rig::new(2, 0, 1, 1);
    rig.groups(1);
    rig.trigger();
    rig.groups(1);
    let later = Extent::From { group: 2 };
    let report = |rig: &mut Rig, extent| {
        let error = fault("overflow");
        rig.selector.fault(error, extent, AfterFault::Recover)
    };
    assert!(report(&mut rig, later));
    assert!(!report(&mut rig, Extent::Unknown));
    assert_eq!(rig.segment().outcome.losses().count(), 1);
}

#[test]
fn a_jump_is_a_loss_up_to_4096_frames() {
    for (jump, entries, kind) in [(4096, 4096, "dropped_frame"), (4097, 1, "counter_mismatch")] {
        let mut rig = Rig::new(1, 1, 1, 1);
        rig.groups(1);
        rig.trigger();
        rig.skipped[0] = jump;
        rig.groups(1);
        let segment = rig.segment();
        let losses = loss_texts(&segment);
        assert_eq!(losses.len(), entries);
        assert!(losses.iter().all(|loss| loss.contains(kind)));
        assert!(matches!(segment.outcome, SegmentOutcome::Invalid { .. }));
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
        let request = rig.key_press();
        let now = rig.now();
        let Admission::Admitted(ticket) = rig.selector.request(request, now) else {
            panic!("refused");
        };
        let commitment = rig.commitment();
        let _ = rig.selector.commit(ticket, commitment);
        let (high, low) = (rig.switch(high), rig.switch(low));
        rig.selector.acknowledged_high(high).unwrap();
        rig.selector.acknowledged_low(low).unwrap();
        rig.groups(1);
        let segment = rig.segment();
        assert_eq!(frame_ids(&segment), [[1, 2], [1, 2]]);
        assert_eq!(
            loss_texts(&segment),
            [format!("Recording Trigger Acknowledgement failed: {text}")]
        );
    }
}

/// A capture that ends early keeps what it has, whatever the reason.
#[test]
fn an_unfinished_window_is_incomplete() {
    let stopped = "acquisition stopped before the segment was complete";
    type End = fn(&mut Rig);
    let ends: [(End, &str, usize); 3] = [
        (|_| (), stopped, 3),
        (
            |rig| {
                let from = Extent::From { group: 2 };
                rig.selector.fault(fault("timeout"), from, AfterFault::Stop);
            },
            "timeout",
            2,
        ),
        (
            |rig| {
                let error = fault("counter");
                rig.selector.fault(error, Extent::Unknown, AfterFault::Stop);
            },
            "counter",
            3,
        ),
    ];
    for (end, cause, kept) in ends {
        let mut rig = Rig::new(2, 1, 5, 1);
        rig.groups(1);
        rig.trigger();
        rig.groups(2);
        end(&mut rig);
        rig.selector.end_acquisition(Audit::Agreed);
        // Groups that were still queued are released.
        rig.observe();
        assert_eq!([rig.ledger.live(0), rig.ledger.live(1)], [kept, kept]);
        let segment = rig.segment();
        assert_eq!(incomplete_cause(&segment), cause);
        let last = loss_texts(&segment).pop();
        assert_eq!(last, Some(format!("capture incomplete: {cause}")));
        let missing: Vec<u64> = (kept as u64..6).collect();
        for camera in &segment.cameras {
            assert_eq!(camera.frames.len(), kept);
            assert_eq!(camera.accounting.missing_positions, missing);
        }
        drop(segment);
        assert!(rig.ledger.is_empty());
    }
}
