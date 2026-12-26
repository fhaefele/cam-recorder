//! What a segment says about its frames.

use crate::rig::*;
use cam_recorder_events::{
    CorrespondenceFault, DeviceNanos, ErrorType, Fault, FaultEvidence, FrameIdSource, FrameSource,
    FrameStatus, ObservationFault,
};
use cam_recorder_segments::*;

const SKIPPED: &str = "imaWorx deliveries span different Frame Triggers";

fn incomplete_cause(outcome: &SegmentOutcome) -> &str {
    match outcome {
        SegmentOutcome::Incomplete { cause, .. } => cause,
        outcome => panic!("expected an incomplete segment, not {outcome:?}"),
    }
}

#[test]
fn the_end_decides_about_groups_that_no_later_group_proves() {
    let refuted = "Frame Trigger correspondence is refuted: 8 Frame Triggers were generated, \
                   but cam-green delivered 7 frames";
    let unknown = "Frame Trigger correspondence could not be confirmed: no pulse count";
    let short = "Frame Trigger correspondence could not be confirmed: \
                 every camera delivered one frame for each of 8 Frame Triggers";
    let unread = |_: &Rig| Err("no pulse count".to_owned());
    let agreed = |rig: &Rig| Ok(rig.audit());
    // The camera skipped a pulse that the timestamps do not show.
    let mismatch = |rig: &Rig| {
        let mut rig = Rig::new(rig.cameras, 1, 1, 1);
        rig.skipped[1] = 1;
        Ok(rig.audit_with(8))
    };
    // A group is still queued.
    let more = |rig: &Rig| Ok(rig.audit_with(8));
    type Audit = fn(&Rig) -> Result<cam_recorder_timing::AuditDecision, String>;
    let cases: [(bool, Audit, Option<&str>); 7] = [
        (true, agreed, None),
        (true, mismatch, Some(refuted)),
        (true, unread, Some(unknown)),
        (true, more, Some(short)),
        // The groups are proven, but the segment is still here.
        (false, mismatch, Some(refuted)),
        (false, unread, None),
        (false, more, None),
    ];
    for (last_is_late, audit, cause) in cases {
        let mut rig = Rig::new(2, 1, 1, 1);
        rig.groups(1);
        rig.trigger();
        if last_is_late {
            rig.delay_next();
        }
        rig.groups(1);
        rig.selector.stop();
        let audit = audit(&rig);
        let contradicts = rig.selector.end_acquisition(audit);
        assert_eq!(contradicts, cause == Some(refuted));
        // The first one counts.
        assert_eq!(rig.end(), contradicts);
        let (segment, outcome) = rig.publish();
        assert_eq!(outcome.failure_cause().as_deref(), cause);
        assert_eq!(outcome.is_valid(), cause.is_none());
        assert_eq!(frame_ids(&segment), [[1, 2], [1, 2]]);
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
        assert_eq!(rig.selector.hand_over().unwrap_err(), Waiting::ForPairing);
        let observed = rig.observe();
        let cameras = |red, green| [(camera_id(0), red), (camera_id(1), green)].into();
        let period = 20_000_000;
        assert_eq!(
            observed.faults,
            [Fault {
                reason: SKIPPED.into(),
                evidence: FaultEvidence::FrameTriggerCorrespondence(CorrespondenceFault {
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
        assert!(segment.cameras[0].accounting.missing_positions.is_empty());
        assert_eq!(segment.cameras[1].accounting.missing_positions, [1]);
        drop(segment);
        assert_eq!(rig.ledger.groups(), 0);
    }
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
        rig.lost_ids[0] = u64::from(gap_before);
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
        assert_eq!(rig.selector.observe(group).unwrap().faults, [missing]);
        assert!(!rig.selector.is_capturing());
        let _ = rig.end();
        let (segment, outcome) = rig.publish();
        assert_eq!(incomplete_cause(&outcome), reason);
        let kept = segment.cameras.iter().map(|camera| camera.frames.len());
        // The other camera was on time. After a gap that is not known.
        assert_eq!(kept.collect::<Vec<_>>(), [3 - gaps, 2]);
    }
}

#[test]
fn a_fault_from_outside_concerns_unpublished_segments_from_its_group_on() {
    let mut rig = Rig::new(2, 0, 1, 3);
    for _ in 0..3 {
        rig.trigger();
        rig.groups(1);
    }
    let first = rig.publish().1;
    let second = rig.selector.hand_over().unwrap();
    assert_eq!(second.provisional_outcome, SegmentOutcome::Valid);
    // The segments are the groups 5, 6 and 7.
    let error = fault("transport fault evidence increased");
    rig.selector.fault(error.clone(), 7, AfterFault::Recover);
    let clear = |rig: &Rig, slot, outcome| rig.selector.clear_for_publication(slot, outcome);
    let clearance = clear(&rig, second.slot, &second.provisional_outcome).unwrap();
    // The same fault was noticed earlier than it seemed.
    rig.selector.fault(error, 6, AfterFault::Recover);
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
    rig.lost_ids[1] = 1;
    let gap = observation(1, 101, 103, FrameStatus::Accepted);
    assert_eq!(rig.observe().faults, [gap]);

    // The first one reports a damaged frame and a lost one.
    for (kind, id, status) in [
        (DamageKind::Corrupt, 103, FrameStatus::Corrupt),
        (DamageKind::Dropped, 104, FrameStatus::Dropped),
    ] {
        let mut group = rig.next();
        group.frames[0].as_mut().unwrap().image = Err(damage(kind));
        let faults = rig.selector.observe(group).unwrap().faults;
        assert_eq!(faults, [observation(0, id - 1, id, status)]);
    }

    // It also starts to count again.
    let mut group = rig.next();
    group.frames[0].as_mut().unwrap().frame_id = 1;
    assert!(rig.selector.observe(group).unwrap().window_complete);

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
        ]
    );
    assert_eq!(outcome.failure_cause().unwrap(), loss_texts(&outcome)[0]);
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

/// The gap belongs to the newest group, although the fault begins with an older
/// one that is not proven.
#[test]
fn a_gap_after_a_late_frame_is_reported_with_its_own_identifiers() {
    let mut rig = Rig::without_recovery(2, 0, 4, 1);
    rig.groups(1);
    rig.trigger();
    rig.delays[0].extend([60, 52]);
    rig.groups(1);
    rig.lost_ids[1] = 1;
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
        group.frames[1].as_mut().unwrap().image = Err(damage(DamageKind::Corrupt));
        assert_eq!(rig.selector.observe(group).unwrap().faults.len(), 1);
    }
    assert_eq!(rig.observe().faults.len(), 1);
    let (_, outcome) = rig.publish();
    let losses: Vec<_> = outcome.losses().collect();
    let [
        Loss::Reported { frame_id: 102, .. },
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
        rig.lost_ids[1] = u64::from(!damaged);
        let mut group = rig.next();
        if damaged {
            group.frames[1].as_mut().unwrap().image = Err(Damage {
                kind: DamageKind::FailedBuffer,
                error_code: Some(-2070),
                error_description: Some("no transfer".into()),
            });
        }
        let observed = rig.selector.observe(group).unwrap();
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
        // A gap says nothing against the frame of the other camera.
        let red = if damaged { vec![1, 2] } else { vec![1, 2, 3] };
        assert_eq!(frame_ids(&segment), [red, vec![1, 2]]);
        assert_eq!(outcome.losses().count(), 2);
    }
}

#[test]
fn a_gap_at_the_trigger_frame_is_one_lost_frame() {
    let mut rig = Rig::without_recovery(2, 0, 1, 1);
    rig.groups(1);
    rig.trigger();
    rig.lost_ids[1] = 1;
    let _ = rig.observe();
    let (segment, outcome) = rig.publish();
    let [
        Loss::Skipped {
            position: 0,
            frame_id: 102,
            ..
        },
    ] = outcome.losses().collect::<Vec<_>>()[..]
    else {
        panic!("{outcome:?}");
    };
    assert!(matches!(outcome, SegmentOutcome::Invalid { .. }));
    assert_eq!(frame_ids(&segment), [[2], [3]]);
}

#[test]
fn a_jump_is_a_loss_up_to_4096_frames() {
    // The broken counter is also listed as the fault that it caused.
    for (jump, kinds) in [
        (4096, vec!["kind=dropped_frame"; 4096]),
        (4097, vec!["kind=counter_mismatch", "acquisition-integrity"]),
    ] {
        let mut rig = Rig::without_recovery(1, 1, 1, 1);
        rig.groups(1);
        rig.trigger();
        rig.lost_ids[0] = jump;
        let _ = rig.observe();
        let (_, outcome) = rig.publish();
        let losses = loss_texts(&outcome);
        assert_eq!(losses.len(), kinds.len());
        let mut pairs = losses.iter().zip(kinds);
        assert!(pairs.all(|(loss, kind)| loss.starts_with(kind)));
        assert!(matches!(outcome, SegmentOutcome::Invalid { .. }));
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
        let _ = rig.selector.commit(ticket, commitment);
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

/// Without any group there is nothing to prove.
#[test]
fn a_segment_without_frames_is_only_incomplete() {
    let mut rig = Rig::new(2, 0, 1, 1);
    rig.groups(1);
    rig.trigger();
    assert!(!rig.selector.end_acquisition(Err("no pulse count".into())));
    let (segment, outcome) = rig.publish();
    assert_eq!(frame_ids(&segment), [[0; 0]; 2]);
    let cause = "acquisition stopped before the segment was complete";
    let losses = [format!("capture incomplete: {cause}")];
    assert_eq!(loss_texts(&outcome), losses);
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
            rig.selector.fault(fault(reason), 7, AfterFault::Stop);
            assert_eq!(rig.selector.hand_over().unwrap_err(), Waiting::ForPairing);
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
        for camera in &segment.cameras {
            assert_eq!(camera.frames.len(), 3);
            assert_eq!(camera.accounting.missing_positions, [3, 4, 5]);
        }
        drop(segment);
        assert_eq!(rig.ledger.groups(), 0);
    }
}
