//! The outcome of a segment can change until it is published.

use crate::rig::*;
use cam_recorder_events::{DeviceNanos, Fault};
use cam_recorder_segments::*;
use cam_recorder_timing::{PulseReading, Refused};
use std::time::Duration;

/// A segment with the frames 1 and 2 that is written while the cameras go on.
fn written(rig: &mut Rig) -> (Slot, SegmentOutcome) {
    rig.groups(1);
    rig.trigger();
    rig.groups(1);
    let handoff = rig.hand_over().unwrap();
    assert_eq!(handoff.provisional_outcome, SegmentOutcome::Valid);
    (handoff.slot, handoff.provisional_outcome)
}

#[test]
fn an_audit_refutes_a_segment_that_is_being_written() {
    let mut rig = Rig::new(2, 1, 1, 1);
    let (slot, outcome) = written(&mut rig);
    let clearance = rig.selector.clear_for_publication(slot, &outcome).unwrap();
    assert_eq!(clearance.outcome(), &SegmentOutcome::Valid);

    // The publication failed. The driver has delivered fewer frames than the
    // program has got.
    let slot = clearance.into_slot();
    rig.silent[1] = 1;
    assert!(rig.end());
    let refusal = rig.selector.clear_for_publication(slot, &outcome);
    let NotCleared::Changed { slot, outcome } = refusal.unwrap_err() else {
        panic!("the outcome is known");
    };
    assert!(matches!(outcome, SegmentOutcome::Invalid { .. }));
    let clearance = rig.selector.clear_for_publication(slot, &outcome).unwrap();
    assert_eq!(clearance.recording_number(), 1);
    rig.selector.release(clearance).unwrap();
    assert_eq!(rig.selector.capacity().outstanding_segments, 0);
}

#[test]
fn a_segment_that_is_released_is_still_judged_until_the_next_acquisition() {
    let mut rig = Rig::new(2, 1, 1, 1);
    let (slot, outcome) = written(&mut rig);
    let clearance = rig.selector.clear_for_publication(slot, &outcome).unwrap();
    let id = clearance.handoff_id().clone();
    rig.selector.release(clearance).unwrap();
    assert_eq!(rig.selector.capacity().outstanding_segments, 0);
    assert_eq!(rig.selector.outcome_of(&id), Some(SegmentOutcome::Valid));

    // The driver has delivered fewer frames than the program has got.
    rig.silent[1] = 1;
    assert!(rig.end());
    let outcome = rig.selector.outcome_of(&id).unwrap();
    assert!(matches!(outcome, SegmentOutcome::Invalid { .. }));
}

#[test]
fn a_late_fault_changes_only_the_affected_released_recordings() {
    let mut rig = Rig::new(2, 1, 1, 1);
    let mut ids = Vec::new();
    for _ in 0..4096 {
        let (slot, outcome) = written(&mut rig);
        let clearance = rig.selector.clear_for_publication(slot, &outcome).unwrap();
        ids.push(clearance.handoff_id().clone());
        rig.selector.release(clearance).unwrap();
    }
    let affected = rig.selector.received_groups() - 1;
    rig.fault("last image", affected, AfterFault::Stop);
    let last = ids.pop().unwrap();
    assert!(matches!(
        rig.selector.outcome_of(&last),
        Some(SegmentOutcome::Invalid { .. })
    ));
    for id in ids {
        assert_eq!(rig.selector.outcome_of(&id), Some(SegmentOutcome::Valid));
    }
}

/// A log has to say that a window was complete before it says that something failed.
#[test]
fn a_complete_segment_stays_so_after_a_fault_that_comes_later() {
    let mut rig = Rig::new(2, 1, 1, 3);
    let (slot, _) = written(&mut rig);
    let id = rig
        .selector
        .clear_for_publication(slot, &SegmentOutcome::Valid);
    let id = id.unwrap().handoff_id().clone();
    rig.groups(1);
    rig.trigger();
    rig.groups(1);
    let waits = |rig: &Rig| {
        let segments = rig.selector.captured();
        let facts = segments.map(|one| (one.recording_number, one.is_full, one.is_refuted));
        facts.collect::<Vec<_>>()
    };
    assert_eq!(waits(&rig), [(2, true, false)]);
    assert_eq!(rig.selector.captured().next().unwrap().images, [2, 2]);

    // It concerns only what comes now, so a third one is cut off.
    rig.groups(1);
    rig.trigger();
    let groups = rig.selector.received_groups();
    rig.fault("synthetic", groups, AfterFault::Stop);
    assert_eq!(waits(&rig), [(2, true, false), (3, false, true)]);
    assert_eq!(rig.selector.outcome_of(&id), Some(SegmentOutcome::Valid));

    // This one can concern all of them.
    rig.fault("another", 0, AfterFault::Stop);
    assert_eq!(waits(&rig), [(2, true, true), (3, false, true)]);
    let outcome = rig.selector.outcome_of(&id).unwrap();
    assert!(matches!(outcome, SegmentOutcome::Invalid { .. }));
}

/// The recordings of every session are counted from 1.
#[test]
fn a_clearance_counts_for_one_segment_and_not_for_its_number() {
    let mut rigs = [(); 2].map(|()| Rig::new(2, 1, 1, 2));
    let handoffs = rigs.each_mut().map(|rig| {
        rig.groups(1);
        rig.trigger();
        rig.groups(1);
        rig.hand_over().unwrap()
    });
    let [first, second] = &mut rigs;
    let [ours, theirs] = handoffs;
    let (id, other_id) = (ours.segment.handoff_id(), theirs.segment.handoff_id());
    assert_ne!(id, other_id);
    let valid = SegmentOutcome::Valid;

    // The other session knows a recording with this number, but not this one.
    let refusal = second.selector.clear_for_publication(ours.slot, &valid);
    let NotCleared::Unknown(slot) = refusal.unwrap_err() else {
        panic!("the segment is not one of this session");
    };
    let clearance = first.selector.clear_for_publication(slot, &valid).unwrap();
    assert_eq!(clearance.recording_number(), theirs.slot.recording_number());

    // It outlives the segment, as the writer needs it to.
    drop(ours.segment);
    assert_eq!(*clearance.handoff_id(), id);
    assert_ne!(*clearance.handoff_id(), other_id);

    // Neither does it free a slot of the other session.
    drop(theirs.segment);
    let NotReleased::Unknown(clearance) = second.selector.release(clearance).unwrap_err() else {
        panic!("the segment is not one of this session");
    };
    assert_eq!(second.selector.capacity().outstanding_segments, 1);
    first.selector.release(clearance).unwrap();
    assert_eq!(first.selector.capacity().outstanding_segments, 0);
    second.selector.abandon(theirs.slot).unwrap();
    assert_eq!(second.selector.capacity().outstanding_segments, 0);
}

/// The pool has room for one window per slot, so a slot with images is in use.
#[test]
fn a_slot_is_free_only_without_its_images() {
    let mut rig = Rig::new(2, 1, 1, 2);
    for published in [true, false] {
        rig.groups(1);
        rig.trigger();
        rig.groups(1);
        let Handoff {
            slot,
            segment,
            provisional_outcome: outcome,
        } = rig.hand_over().unwrap();
        if published {
            let clearance = rig.selector.clear_for_publication(slot, &outcome).unwrap();
            let refusal = rig.selector.release(clearance).unwrap_err();
            let NotReleased::StillHeld(clearance) = refusal else {
                panic!("the segment is one of this session");
            };
            assert_eq!(rig.selector.capacity().outstanding_segments, 1);
            drop(segment);
            rig.selector.release(clearance).unwrap();
        } else {
            let refusal = rig.selector.abandon(slot).unwrap_err();
            let NotReleased::StillHeld(slot) = refusal else {
                panic!("the segment is one of this session");
            };
            assert_eq!(rig.selector.capacity().outstanding_segments, 1);
            drop(segment);
            rig.selector.abandon(slot).unwrap();
        }
        assert_eq!(rig.selector.capacity().outstanding_segments, 0);
    }
}

/// What was compared with the pulse counter does not depend on anything later.
#[test]
fn faults_after_a_proven_segment_do_not_concern_it() {
    type Later = fn(&mut Rig);
    fn gap(rig: &mut Rig, camera: usize) {
        rig.lose(camera, 1);
        let _ = rig.observe();
    }
    fn silence(rig: &mut Rig, camera: usize) {
        let mut group = rig.next();
        group.frames[camera] = None;
        let _ = rig.observe_group(group);
    }
    let cases: [Later; 6] = [
        |rig| {
            gap(rig, 0);
            gap(rig, 1);
        },
        |rig| {
            gap(rig, 1);
            gap(rig, 1);
        },
        |rig| {
            silence(rig, 0);
            gap(rig, 1);
        },
        |rig| {
            gap(rig, 0);
            silence(rig, 1);
        },
        // The camera skips a pulse, and another one before the pulses stop.
        |rig| {
            rig.skipped[1] += 1;
            let _ = rig.observe();
            let _ = rig.observe();
            rig.skipped[0] += 1;
            let _ = rig.observe();
        },
        |rig| {
            rig.fault("cable", rig.next_group, AfterFault::Recover);
        },
    ];
    for later in cases {
        for audited in [true, false] {
            let mut rig = Rig::new(2, 1, 1, 1);
            let (slot, outcome) = written(&mut rig);
            later(&mut rig);
            rig.groups(1);
            assert_eq!(rig.selector.state(), State::Recovering);
            let contradicts = match audited {
                true => rig.end(),
                false => rig.end_unread(),
            };
            assert!(!contradicts);
            // The next acquisition says nothing about this segment.
            rig.restart(window(1, 1)).unwrap();
            rig.settle();
            let clearance = rig.selector.clear_for_publication(slot, &outcome).unwrap();
            assert_eq!(clearance.outcome(), &SegmentOutcome::Valid);
        }
    }
}

/// The program gave up reading the counters, but they settle after all.
#[test]
fn counts_that_come_late_decide_until_the_handoff() {
    let unread = "Frame Trigger correspondence could not be confirmed: no pulse count";
    for handed_over in [false, true] {
        let mut rig = Rig::new(2, 1, 1, 1);
        rig.groups(1);
        rig.trigger();
        rig.delay_next();
        rig.groups(1);
        assert!(!rig.end_unread());
        if handed_over {
            let handoff = rig.hand_over().unwrap();
            let written = handoff.provisional_outcome;
            assert_eq!(loss_texts(&written), [unread]);
            assert!(!rig.end());
            let clearance = rig.selector.clear_for_publication(handoff.slot, &written);
            assert_eq!(clearance.unwrap().outcome(), &written);
        } else {
            assert!(!rig.end());
            assert_eq!(rig.publish().1, SegmentOutcome::Valid);
        }
    }
}

/// A rig with a finished segment that nothing has proven, because the pulse counter
/// is not read.
fn unproven() -> Rig {
    let mut rig = Rig::unsettled(2, window(1, 1), 1, true, 50.0);
    rig.reads = false;
    rig.settle();
    rig.groups(1);
    rig.trigger();
    rig.groups(1);
    assert_eq!(rig.hand_over().unwrap_err(), Waiting::ForPairing);
    rig
}

const NEVER_PROVEN: &str = "Frame Trigger correspondence could not be confirmed: \
                            nothing proved it in time after the last frame";

/// It would block the only slot for as long as the pulses run.
#[test]
fn a_segment_that_nothing_proves_in_time_is_invalid_for_good() {
    for tuning in [false, true] {
        let mut rig = unproven();
        if tuning {
            rig.selector.begin_tuning().unwrap();
        }
        // The limit is ten periods and five seconds, and only more than that is too long.
        rig.groups(260);
        assert_eq!(rig.hand_over().unwrap_err(), Waiting::ForPairing);
        assert!(!rig.selector.is_eligible());
        rig.groups(1);
        let handoff = rig.hand_over().unwrap();
        let written = handoff.provisional_outcome;
        assert_eq!(loss_texts(&written), [NEVER_PROVEN]);
        assert!(matches!(written, SegmentOutcome::Invalid { .. }));
        drop(handoff.segment);

        // These would have been a proof.
        rig.reads = true;
        rig.groups(3);
        let clearance = rig.selector.clear_for_publication(handoff.slot, &written);
        rig.selector.release(clearance.unwrap()).unwrap();
        if tuning {
            assert_eq!(rig.selector.state(), State::Tuning);
        } else {
            rig.trigger();
            rig.groups(1);
            assert_eq!(rig.publish().1, SegmentOutcome::Valid);
        }
    }
}

/// The writer has already stored the reason why this segment is invalid.
/// It must add the new evidence before it gets permission to publish.
fn check_late_contradiction(rig: &mut Rig, handoff: Handoff<Image>, fault: Fault) {
    assert!(fault.reason.starts_with(CONTRADICTION));
    let written = handoff.provisional_outcome;
    assert!(matches!(written, SegmentOutcome::Invalid { .. }));
    let mut expected = loss_texts(&written);
    assert!(!expected.contains(&fault.reason));
    expected.push(fault.reason);
    let id = handoff.segment.handoff_id();
    drop(handoff.segment);
    let refusal = rig.selector.clear_for_publication(handoff.slot, &written);
    let NotCleared::Changed { slot, outcome } = refusal.unwrap_err() else {
        panic!("the slot is known");
    };
    assert_eq!(loss_texts(&outcome), expected);
    assert_eq!(outcome.failure_cause(), written.failure_cause());
    assert_eq!(rig.selector.outcome_of(&id).as_ref(), Some(&outcome));
    let clearance = rig.selector.clear_for_publication(slot, &outcome).unwrap();
    rig.selector.release(clearance).unwrap();
}

#[test]
fn an_invalid_handoff_keeps_the_timeout_when_the_counter_later_contradicts_the_frames() {
    for misses_only_later_frames in [false, true] {
        let mut rig = unproven();
        rig.groups(261);
        let handoff = rig.hand_over().unwrap();
        assert_eq!(loss_texts(&handoff.provisional_outcome), [NEVER_PROVEN]);
        // These readings would have proven the segment in time.
        rig.reads = true;
        rig.groups(3);
        if misses_only_later_frames {
            // Missing frames at the stop do not refute the earlier comparison.
            rig.skipped[1] = 1;
            let missing = rig.end_after(rig.pulses()).unwrap();
            assert!(missing.reason.ends_with("no timestamp shows why"));
            let written = &handoff.provisional_outcome;
            let permission = rig.selector.clear_for_publication(handoff.slot, written);
            assert_eq!(permission.unwrap().outcome(), written);
        } else {
            rig.reads = false;
            rig.groups(1);
            let fault = rig.read_pulses(rig.next_group - 1).unwrap();
            check_late_contradiction(&mut rig, handoff, fault);
        }
    }
}

#[test]
fn an_invalid_handoff_keeps_the_objection_and_the_late_count_across_recovery() {
    let mut rig = unproven();
    rig.lose(1, 1);
    assert_eq!(rig.observe().faults.len(), 1);
    let handoff = rig.hand_over().unwrap();
    assert_eq!(
        loss_texts(&handoff.provisional_outcome),
        ["Frame Trigger correspondence is not proven from position 0 on"]
    );
    rig.silent[1] = 1;
    let fault = rig.end_after(rig.pulses()).unwrap();
    rig.restart(window(1, 1)).unwrap();
    check_late_contradiction(&mut rig, handoff, fault);
}

#[test]
fn an_invalid_handoff_keeps_both_contradictions_when_an_extra_group_arrives() {
    let mut rig = unproven();
    rig.skipped[1] = 1;
    let missing = rig.end_after(rig.pulses()).unwrap();
    assert!(missing.reason.ends_with("no timestamp shows why"));
    let handoff = rig.hand_over().unwrap();
    assert!(loss_texts(&handoff.provisional_outcome).contains(&missing.reason));
    rig.skipped[1] = 0;
    let mut faults = rig.observe().faults;
    assert_eq!(faults.len(), 1);
    check_late_contradiction(&mut rig, handoff, faults.remove(0));
}

#[test]
fn an_invalid_handoff_keeps_the_failed_read_when_final_counts_arrive_late() {
    let mut rig = unproven();
    assert!(!rig.end_unread());
    let handoff = rig.hand_over().unwrap();
    assert_eq!(
        loss_texts(&handoff.provisional_outcome),
        ["Frame Trigger correspondence could not be confirmed: no pulse count"]
    );
    rig.silent[1] = 1;
    let fault = rig.end_after(rig.pulses()).unwrap();
    check_late_contradiction(&mut rig, handoff, fault);
}

/// A late frame can prove a stronger contradiction while the writer
/// stores the first one, or before it has even asked for clearance.
#[test]
fn an_invalid_handoff_keeps_both_contradictions_across_rewrites() {
    for rewrites_first in [true, false] {
        let mut rig = unproven();
        assert!(!rig.end_unread());
        let handoff = rig.hand_over().unwrap();
        let id = handoff.segment.handoff_id();
        drop(handoff.segment);
        let mut slot = handoff.slot;
        let mut written = handoff.provisional_outcome;
        let mut expected = loss_texts(&written);
        assert_eq!(expected.len(), 1);
        assert!(expected[0].ends_with("no pulse count"));

        rig.skipped[1] = 1;
        let missing = rig.end_after(rig.pulses()).unwrap();
        assert!(missing.reason.ends_with("no timestamp shows why"));
        expected.push(missing.reason);
        if rewrites_first {
            let refusal = rig.selector.clear_for_publication(slot, &written);
            let NotCleared::Changed {
                slot: again,
                outcome,
            } = refusal.unwrap_err()
            else {
                panic!("the slot is known");
            };
            assert_eq!(loss_texts(&outcome), expected);
            slot = again;
            written = outcome;
        }

        rig.skipped[1] = 0;
        let faults = rig.observe().faults;
        assert_eq!(faults.len(), 1);
        assert!(faults[0].reason.starts_with(CONTRADICTION));
        expected.push(faults[0].reason.clone());
        assert_eq!(loss_texts(&rig.selector.outcome_of(&id).unwrap()), expected);
        let refusal = rig.selector.clear_for_publication(slot, &written);
        let NotCleared::Changed { slot, outcome } = refusal.unwrap_err() else {
            panic!("the slot is known");
        };
        assert_eq!(loss_texts(&outcome), expected);
        let clearance = rig.selector.clear_for_publication(slot, &outcome).unwrap();
        rig.selector.release(clearance).unwrap();
    }
}

/// The program was busy for longer than the limit. The next group proves the segment.
#[test]
fn a_group_that_comes_late_still_proves_a_segment() {
    let mut rig = Rig::new(2, 1, 1, 1);
    rig.groups(1);
    rig.trigger();
    rig.delay_next();
    rig.groups(1);
    assert_eq!(rig.hand_over().unwrap_err(), Waiting::ForPairing);
    let mut group = rig.next();
    for frame in group.frames.iter_mut().flatten().flatten() {
        frame.received_ns = later(frame.received_ns, 2 * rig.longest_wait());
    }
    rig.reads = false;
    assert_eq!(rig.observe_group(group).faults, []);
    assert_eq!(rig.publish().1, SegmentOutcome::Valid);
}

/// The first call for the counter took a second. The readings after it prove the segment.
#[test]
fn a_pause_in_the_readings_does_not_count_as_waiting() {
    let mut rig = unproven();
    rig.groups(50);
    assert_eq!(rig.hand_over().unwrap_err(), Waiting::ForPairing);
    rig.reads = true;
    let mut groups = 0;
    let handoff = loop {
        rig.groups(1);
        groups += 1;
        assert!(groups < 40, "no proof after the pause");
        if let Ok(handoff) = rig.hand_over() {
            break handoff;
        }
    };
    assert_eq!(handoff.provisional_outcome, SegmentOutcome::Valid);
}

/// The timestamps show no fault up to the gap, but they are no proof.
#[test]
fn a_fault_refutes_a_segment_that_was_not_compared() {
    let mut rig = unproven();
    rig.lose(1, 1);
    assert_eq!(rig.observe().faults.len(), 1);
    let (_, outcome) = rig.publish();
    let doubt = "Frame Trigger correspondence is not proven from position 0 on";
    assert_eq!(loss_texts(&outcome), [doubt]);
}

/// The counts at the end can still prove it, and no request needs the slot.
#[test]
fn a_session_that_stops_waits_for_the_end() {
    type Close = fn(&mut Rig);
    let cases: [Close; 4] = [
        |rig| rig.selector.stop(),
        |rig| {
            rig.fault("cable", rig.next_group, AfterFault::Recover);
        },
        |rig| {
            rig.selector.begin_tuning().unwrap();
            rig.stop_generator();
        },
        |rig| {
            rig.stop_generator();
        },
    ];
    for close in cases {
        let mut rig = unproven();
        close(&mut rig);
        rig.groups(20);
        assert_eq!(rig.hand_over().unwrap_err(), Waiting::ForPairing);
        assert!(!rig.end());
        assert_eq!(rig.publish().1, SegmentOutcome::Valid);
    }
}

/// The frame of one camera comes 12 ms before its pulse. So the expected time was wrong,
/// and nothing that was compared before is certain.
#[test]
fn a_fault_and_a_contradiction_of_one_group_are_both_reported() {
    let mut rig = Rig::new(2, 1, 1, 1);
    let (slot, valid) = written(&mut rig);
    rig.delays[1].push_back(-60);
    let faults = rig.observe().faults;
    let [fault, contradiction] = &faults[..] else {
        panic!("expected two faults, not {faults:?}");
    };
    assert!(
        fault
            .reason
            .contains("a frame arrived before its Frame Trigger")
    );
    assert!(contradiction.reason.starts_with(CONTRADICTION));
    rig.groups(1);
    assert!(!rig.end());
    let refusal = rig.selector.clear_for_publication(slot, &valid);
    let NotCleared::Changed { outcome, .. } = refusal.unwrap_err() else {
        panic!("the slot is known");
    };
    assert_eq!(loss_texts(&outcome), [contradiction.reason.as_str()]);
}

/// The first fault ends the use of the frames, but not what they can refute.
#[test]
fn a_group_after_a_fault_can_show_a_contradiction() {
    let mut rig = Rig::new(2, 1, 1, 1);
    let (slot, valid) = written(&mut rig);
    rig.lose(1, 1);
    assert_eq!(rig.observe().faults.len(), 1);
    for delays in &mut rig.delays {
        delays.push_back(-25);
    }
    let faults = rig.observe().faults;
    assert_eq!(faults.len(), 1);
    assert!(faults[0].reason.starts_with(CONTRADICTION));
    let refusal = rig.selector.clear_for_publication(slot, &valid);
    assert!(matches!(refusal, Err(NotCleared::Changed { .. })));
}

/// A number that the driver does not tell must not look like a counter that started again.
/// The frames of the camera would then say nothing any more.
#[test]
fn a_frame_after_one_without_a_number_can_show_a_contradiction() {
    let mut rig = Rig::new(1, 1, 1, 1);
    let (slot, valid) = written(&mut rig);
    let mut group = rig.next();
    fail(&mut group, 0, DamageKind::Corrupt).frame_id = None;
    assert_eq!(rig.observe_group(group).faults.len(), 1);
    rig.delays[0].push_back(-25);
    let faults = rig.observe().faults;
    assert_eq!(faults.len(), 1);
    assert!(faults[0].reason.starts_with(CONTRADICTION));
    let refusal = rig.selector.clear_for_publication(slot, &valid);
    assert!(matches!(refusal, Err(NotCleared::Changed { .. })));
}

/// The driver reports a failed image where there was none. It makes up for a pulse that the
/// camera has skipped, although every frame belongs to the pulse after its own.
#[test]
fn a_failed_image_without_a_number_proves_nothing() {
    // Without readings the counts of the end agree. With them, the failed image comes so soon
    // that no pulse seems to be skipped before it.
    for (reads, delay) in [(false, 0), (true, -90)] {
        let mut rig = Rig::unsettled(1, window(1, 1), 1, true, 50.0);
        rig.skipped[0] = 1;
        rig.reads = reads;
        rig.settle();
        rig.groups(1);
        rig.trigger();
        rig.groups(1);
        assert_eq!(rig.hand_over().unwrap_err(), Waiting::ForPairing);
        rig.delays[0].push_back(delay);
        let mut group = rig.next();
        fail(&mut group, 0, DamageKind::FailedBuffer).frame_id = None;
        let _ = rig.observe_group(group);
        rig.skipped[0] = 0;
        assert!(!rig.end());
        let outcome = rig.publish().1;
        assert!(!outcome.is_valid(), "{reads}");
    }
}

/// The next image then has the first time that counts. It must not look like one that came
/// before its pulse.
#[test]
fn a_time_that_went_back_after_a_failed_image_without_a_number_is_no_contradiction() {
    let mut rig = Rig::unsettled(2, window(1, 1), 1, true, 50.0);
    let mut group = rig.next();
    fail(&mut group, 1, DamageKind::FailedBuffer).frame_id = None;
    assert_eq!(rig.observe_group(group).faults.len(), 1);
    let mut group = rig.next();
    good(&mut group, 1).timestamp_ns = Some(DeviceNanos(1));
    assert_eq!(rig.observe_group(group).faults, []);
}

/// Its later times rise again, but seem to come before their pulses. All cameras share the
/// clock, so it is enough if one of them shows the step.
#[test]
fn a_clock_that_goes_back_does_not_refute_what_was_proven() {
    #[derive(Clone, Copy, Debug)]
    enum Red {
        Good,
        Damaged,
        WithoutNumber,
    }
    let reds = [Red::Good, Red::Damaged, Red::WithoutNumber];
    // Whether the clock of the green camera goes back too, and whether the driver loses its
    // frame then. The next one is later than the last one before the step.
    let greens = [(false, false), (true, false), (true, true)];
    for (red, (is_stepped, is_lost)) in reds.into_iter().flat_map(|red| greens.map(|g| (red, g))) {
        let mut rig = Rig::new(2, 1, 1, 1);
        let (slot, valid) = written(&mut rig);
        for number in 0..8 {
            let is_step = number % 4 == 0;
            if is_step {
                rig.clock_back_ns[0] += 25_000_000;
                rig.clock_back_ns[1] += if is_stepped { 25_000_000 } else { 0 };
                rig.lose(1, u64::from(is_lost));
            }
            let mut group = rig.next();
            match red {
                Red::Damaged if is_step => drop(fail(&mut group, 0, DamageKind::Corrupt)),
                Red::WithoutNumber if is_step => {
                    fail(&mut group, 0, DamageKind::FailedBuffer).frame_id = None;
                }
                _ => {}
            }
            let faults = rig.observe_group(group).faults;
            assert_eq!(faults.is_empty(), number > 0, "{faults:?}");
        }
        assert!(!rig.end(), "{red:?} {is_stepped} {is_lost}");
        let clearance = rig.selector.clear_for_publication(slot, &valid);
        assert!(clearance.is_ok(), "{red:?} {is_stepped} {is_lost}");
    }
}

/// The first camera is late in the last group of the segment. The next one shows that it has
/// caught up, although the image of the other camera has failed.
#[test]
fn another_camera_can_finish_a_proof_in_the_group_of_a_failed_image() {
    let mut rig = Rig::new(2, 1, 1, 1);
    rig.groups(1);
    rig.trigger();
    rig.delay_next();
    rig.groups(1);
    assert_eq!(rig.hand_over().unwrap_err(), Waiting::ForPairing);
    let mut group = rig.next();
    fail(&mut group, 1, DamageKind::FailedBuffer).frame_id = None;
    assert_eq!(rig.observe_group(group).faults.len(), 1);
    assert_eq!(rig.publish().1, SegmentOutcome::Valid);
}

/// Nobody knows which cameras its frames are from. So they neither prove the segment
/// before it nor contradict the counts of the end.
#[test]
fn a_group_with_a_wrong_number_of_frames_is_no_evidence() {
    // The second camera skips a pulse in the last group of the segment. Another frame in
    // its place comes in time.
    let mut rig = Rig::without_recovery(2, 1, 1, 1);
    rig.groups(1);
    rig.trigger();
    rig.skipped[1] = 1;
    rig.groups(1);
    assert_eq!(rig.hand_over().unwrap_err(), Waiting::ForPairing);
    let mut group = rig.next();
    let red = good(&mut group, 0);
    let DeviceNanos(ended_ns) = red.timestamp_ns.unwrap();
    let extra = FailedFrame {
        frame_id: Some(red.frame_id),
        timestamp_ns: Some(DeviceNanos(ended_ns + 10_000)),
        received_ns: Some(red.received_ns),
        damage: damage(DamageKind::Corrupt),
    };
    group.frames.insert(1, Some(Err(extra)));
    let mut faults = rig.observe_group(group).faults.into_iter();
    assert!(faults.any(|fault| fault.reason == "expected frames of 2 cameras but got 3"));
    assert_eq!(rig.selector.boundary(), None);
    let _ = rig.end();
    assert!(!rig.publish().1.is_valid());

    // A frame is missing, but the driver has counted it.
    let mut rig = Rig::without_recovery(2, 1, 1, 1);
    let (slot, valid) = written(&mut rig);
    let mut group = rig.next();
    drop(group.frames.remove(0));
    let faults = rig.observe_group(group).faults;
    assert_eq!(faults.len(), 1);
    assert_eq!(faults[0].reason, "expected frames of 2 cameras but got 1");
    assert!(!rig.end());
    let clearance = rig.selector.clear_for_publication(slot, &valid);
    assert_eq!(clearance.unwrap().outcome(), &SegmentOutcome::Valid);
}

/// The first segment is at the writer, the second one waits for its acknowledgement
/// and the third one is being captured.
#[test]
fn a_contradiction_while_pulses_run_refutes_every_segment_at_once() {
    type Contradict = fn(&mut Rig) -> Vec<Fault>;
    let cases: [(Contradict, &str); 2] = [
        // The counter stands still, but another group comes.
        (
            |rig| {
                rig.reads = false;
                assert_eq!(rig.observe().faults, []);
                rig.read_pulses(rig.next_group - 1).into_iter().collect()
            },
            "15 groups were received, but only 14 Frame Triggers were counted",
        ),
        // The frames of all cameras come 5 ms sooner than their exposure allows.
        (
            |rig| {
                rig.delays
                    .iter_mut()
                    .for_each(|delays| delays.push_back(-25));
                rig.observe().faults
            },
            "the frame of camera cam-red in group 14 ended 3370.1 us before its Frame Trigger can \
             have caused it. Either the generator is faster than its setting, or a setting of the \
             camera differs from the one read back, or the counter misses pulses",
        ),
    ];
    for (contradict, problem) in cases {
        let reason = format!("{CONTRADICTION}{problem}");
        for (auto_recovery, state) in [(true, State::Recovering), (false, State::Stopping)] {
            let mut rig = match auto_recovery {
                true => Rig::new(2, 1, 3, 3),
                false => Rig::without_recovery(2, 1, 3, 3),
            };
            for _ in 0..2 {
                rig.groups(1);
                rig.trigger();
                rig.groups(3);
            }
            let handoff = rig.hand_over().unwrap();
            let outcome = handoff.provisional_outcome;
            assert_eq!(outcome, SegmentOutcome::Valid);
            rig.groups(1);
            rig.trigger();
            let faults = contradict(&mut rig);
            assert_eq!(faults.len(), 1);
            assert_eq!(faults[0].reason, reason);
            assert_eq!(rig.selector.state(), state);
            // It is reported once.
            rig.reads = false;
            rig.groups(1);
            assert!(!rig.end());

            let refusal = rig.selector.clear_for_publication(handoff.slot, &outcome);
            let NotCleared::Changed { outcome, .. } = refusal.unwrap_err() else {
                panic!("the slot is known");
            };
            assert_eq!(loss_texts(&outcome), [reason.as_str()]);
            assert_eq!(loss_texts(&rig.publish().1), [reason.as_str()]);
            let (segment, outcome) = rig.publish();
            assert_eq!(segment.cameras()[0].frames.len(), 2);
            let ended = format!("capture incomplete: {reason}");
            assert_eq!(loss_texts(&outcome), [reason.as_str(), &ended]);
        }
    }
}

/// Frames that are missing at the end leave a compared segment valid. A frame more than
/// was counted does not, and it is found only afterwards.
#[test]
fn a_second_contradiction_is_reported_once_and_refutes_the_compared_segments_too() {
    let mut rig = Rig::without_recovery(2, 1, 1, 2);
    let (slot, valid) = written(&mut rig);
    rig.groups(1);
    rig.trigger();
    rig.delay_next();
    rig.groups(1);
    assert_eq!(rig.hand_over().unwrap_err(), Waiting::ForPairing);
    rig.skipped[1] = 1;
    let missing = rig.end_after(rig.pulses()).unwrap();
    assert!(missing.reason.starts_with(CONTRADICTION));
    assert!(missing.reason.ends_with("no timestamp shows why"));
    assert!(missing.reason.contains("cam-green"));
    let clearance = rig.selector.clear_for_publication(slot, &valid).unwrap();
    assert_eq!(clearance.outcome(), &SegmentOutcome::Valid);

    // The program gets a frame of this camera that nobody has counted.
    rig.reads = false;
    rig.skipped[1] = 0;
    let faults = [rig.observe().faults, rig.observe().faults].concat();
    let reasons: Vec<_> = faults.iter().map(|fault| fault.reason.as_str()).collect();
    let counted = rig.next_group - 2;
    let reason = format!(
        "{CONTRADICTION}{} frames were received from camera cam-green, but only {counted} were counted",
        counted + 1
    );
    assert_eq!(reasons, [reason.as_str()]);
    let slot = clearance.into_slot();
    let refusal = rig.selector.clear_for_publication(slot, &valid);
    let NotCleared::Changed { outcome, .. } = refusal.unwrap_err() else {
        panic!("the slot is known");
    };
    assert_eq!(loss_texts(&outcome), [reason.as_str()]);
    let losses = loss_texts(&rig.publish().1);
    assert!(losses.contains(&reason) && !losses.contains(&missing.reason));
}

/// Nothing has to come after the contradiction for the segment to leave.
#[test]
fn a_contradiction_refutes_a_segment_that_waits_for_its_proof() {
    let mut rig = unproven();
    assert_eq!(rig.read_pulses(rig.next_group), None);
    assert_eq!(rig.observe().faults, []);
    assert_eq!(rig.hand_over().unwrap_err(), Waiting::ForPairing);
    let fault = rig.read_pulses(rig.next_group - 1).unwrap();
    assert!(fault.reason.starts_with(CONTRADICTION));
    let (_, outcome) = rig.publish();
    assert_eq!(loss_texts(&outcome)[0], fault.reason);
    assert!(matches!(outcome, SegmentOutcome::Invalid { .. }));
}

#[test]
fn after_a_count_that_cannot_be_true_the_next_one_is_compared_again() {
    let mut rig = unproven();
    let refused = rig.try_reading(rig.pulses() + 1000);
    assert!(matches!(refused, Err(Refused::Failed(_))));
    assert_eq!(rig.hand_over().unwrap_err(), Waiting::ForPairing);
    rig.reads = true;
    rig.groups(2);
    assert_eq!(rig.publish().1, SegmentOutcome::Valid);
}

/// The counter may have started again, so its values say nothing about the pulses.
#[test]
fn two_counts_in_a_row_that_cannot_be_true_end_the_comparison() {
    let mut rig = unproven();
    let count = rig.pulses() + 1000;
    for (count, is_found) in [(count, false), (count + 1, true), (rig.pulses(), false)] {
        match rig.try_reading(count) {
            Ok(fault) => assert!(is_found && fault.is_some()),
            Err(refused) => assert!(!is_found && matches!(refused, Refused::Failed(_))),
        }
    }
    assert_eq!(rig.hand_over().unwrap_err(), Waiting::ForPairing);
    assert!(!rig.end());
    let outcome = rig.publish().1;
    assert!(loss_texts(&outcome)[0].contains("could not be confirmed"));
    assert!(matches!(outcome, SegmentOutcome::Invalid { .. }));
}

/// Reads two counts that cannot be true. Returns the reason of the fault.
fn lose_counter(rig: &mut Rig) -> String {
    rig.reads = false;
    let count = rig.pulses() + 1000;
    assert!(matches!(rig.try_reading(count), Err(Refused::Failed(_))));
    let fault = rig.try_reading(count).unwrap().unwrap();
    let lost = "imaWorx Frame Triggers can no longer be counted: pulse count rose by 1000, ";
    assert!(fault.reason.starts_with(lost), "{fault:?}");
    // It is reported once.
    assert!(rig.try_reading(count).is_err());
    fault.reason
}

/// The counter may have started again together with the generator, so what was read before
/// says nothing about later frames, however good they look.
#[test]
fn a_lost_counter_ends_an_open_capture_and_keeps_what_was_proven() {
    type Prepare = fn(&mut Rig);
    let cases: [(bool, Prepare, State); 3] = [
        (true, |_| {}, State::Recovering),
        (false, |_| {}, State::Stopping),
        (true, |rig| rig.selector.stop(), State::Stopping),
    ];
    for (auto_recovery, prepare, state) in cases {
        let mut rig = match auto_recovery {
            true => Rig::new(2, 1, 2, 2),
            false => Rig::without_recovery(2, 1, 2, 2),
        };
        rig.groups(1);
        rig.trigger();
        rig.groups(3);
        rig.trigger();
        rig.groups(1);
        prepare(&mut rig);
        let reason = lose_counter(&mut rig);
        assert_eq!(rig.selector.state(), state);
        assert!(!rig.selector.is_capturing());
        rig.groups(3);
        assert!(!rig.end());
        assert_eq!(rig.publish().1, SegmentOutcome::Valid);
        let (segment, outcome) = rig.publish();
        assert!(matches!(outcome, SegmentOutcome::Incomplete { .. }));
        assert_eq!(outcome.failure_cause().unwrap(), reason);
        assert_eq!(segment.cameras()[0].frames.len(), 2);
    }
}

/// The groups are stuck on their way, so the readings are too many to keep.
#[test]
fn a_counter_whose_readings_wait_too_long_for_groups_is_lost() {
    let mut rig = Rig::new(2, 1, 1, 2);
    let (slot, valid) = written(&mut rig);
    rig.groups(1);
    rig.trigger();
    rig.reads = false;
    let mut faults = Vec::new();
    for _ in 0..1100 {
        // The rig reads the clock at the pulse that it counts.
        rig.next_group += 1;
        faults.extend(rig.try_reading(rig.pulses()).ok().flatten());
    }
    assert_eq!(faults.len(), 1);
    let lost = "can no longer be counted: the groups are more than 1024 readings behind";
    assert!(faults[0].reason.contains(lost), "{faults:?}");
    assert_eq!(rig.selector.state(), State::Recovering);
    assert!(rig.selector.clear_for_publication(slot, &valid).is_ok());
    let outcome = rig.publish().1;
    assert!(
        matches!(outcome, SegmentOutcome::Incomplete { cause, .. } if cause == faults[0].reason)
    );
}

/// The frame is so late that only the next group shows its pulse. After the loss it does not.
#[test]
fn a_finished_segment_that_was_not_proven_before_the_loss_ends_as_invalid() {
    for is_lost in [false, true] {
        let mut rig = Rig::new(2, 1, 1, 1);
        rig.groups(1);
        rig.trigger();
        rig.delays[0].push_back(99);
        rig.groups(1);
        if is_lost {
            lose_counter(&mut rig);
        }
        rig.groups(3);
        if is_lost {
            assert_eq!(rig.hand_over().unwrap_err(), Waiting::ForPairing);
            assert!(!rig.end());
        }
        assert_eq!(rig.publish().1.is_valid(), !is_lost);
    }
}

/// The first count that cannot be true comes while pulses run, the second one at the end.
#[test]
fn a_counter_that_is_lost_at_the_end_is_reported_once() {
    let mut rig = Rig::new(2, 1, 1, 1);
    let (slot, valid) = written(&mut rig);
    let pulses = rig.pulses();
    assert!(rig.try_reading(pulses + 1000).is_err());
    let fault = rig.end_showing(pulses + 1000, pulses).unwrap();
    assert!(fault.reason.contains("can no longer be counted"));
    assert!(rig.try_reading(pulses).is_err());
    let clearance = rig.selector.clear_for_publication(slot, &valid);
    assert_eq!(clearance.unwrap().outcome(), &SegmentOutcome::Valid);
}

/// The same counts show that a frame is missing.
#[test]
fn a_contradiction_comes_before_the_loss_of_the_counter() {
    let mut rig = Rig::new(2, 1, 1, 1);
    let pulses = rig.pulses();
    assert!(rig.try_reading(pulses + 1000).is_err());
    rig.silent[0] += 1;
    let fault = rig.end_showing(pulses + 1000, pulses).unwrap();
    assert!(fault.reason.starts_with(CONTRADICTION));
}

/// A fault during tuning is one like any other, also after the stop command.
#[test]
fn a_lost_counter_during_tuning_leads_to_a_recovery_or_ends_the_session() {
    for (auto_recovery, state) in [(true, State::Recovering), (false, State::Stopping)] {
        for is_stopped in [false, true] {
            let mut rig = match auto_recovery {
                true => Rig::new(2, 1, 1, 1),
                false => Rig::without_recovery(2, 1, 1, 1),
            };
            rig.selector.begin_tuning().unwrap();
            assert_eq!(rig.selector.state(), State::Tuning);
            if is_stopped {
                rig.stop_generator();
            }
            lose_counter(&mut rig);
            assert_eq!(rig.selector.state(), state);
            assert!(!rig.end());
            let restarted = rig.restart(window(1, 1));
            assert_eq!(restarted.is_ok(), auto_recovery);
        }
    }
}

#[test]
fn only_a_restart_counts_again_after_the_counter_was_lost() {
    let mut rig = Rig::new(2, 1, 2, 1);
    lose_counter(&mut rig);
    assert!(!rig.end());
    rig.restart(window(1, 2)).unwrap();
    rig.reads = true;
    rig.settle();
    rig.groups(1);
    let now = rig.now();
    rig.selector.reopen(now).unwrap();
    rig.trigger();
    rig.groups(2);
    assert_eq!(rig.publish().1, SegmentOutcome::Valid);
}

/// The frames were on their way when the generator was told to stop.
#[test]
fn a_group_after_the_stop_command_can_show_a_contradiction() {
    let mut rig = Rig::without_recovery(2, 1, 1, 1);
    let (slot, valid) = written(&mut rig);
    rig.selector.stop();
    rig.stop_generator();
    rig.reads = false;
    for delays in &mut rig.delays {
        delays.push_back(-25);
    }
    let faults = rig.observe().faults;
    assert_eq!(faults.len(), 1);
    assert!(faults[0].reason.starts_with(CONTRADICTION));
    // It is reported once.
    rig.groups(1);
    assert!(!rig.end());
    let refusal = rig.selector.clear_for_publication(slot, &valid);
    let NotCleared::Changed { outcome, .. } = refusal.unwrap_err() else {
        panic!("the slot is known");
    };
    assert_eq!(loss_texts(&outcome), [faults[0].reason.as_str()]);
}

/// The previous transfer shows that a reading near the end of the 20 ms
/// period must include this pulse, even if this group arrived late. For a
/// reading 1.5 ms into the period, only a prompt receipt establishes that.
#[test]
fn the_newest_frame_of_a_group_is_compared_with_the_counter() {
    for (is_late, early_read, contradicted) in [
        (false, false, true),
        (true, false, true),
        (false, true, true),
        (true, true, false),
    ] {
        let mut rig = Rig::new(2, 1, 1, 1);
        rig.reads = false;
        let count = rig.next_group;
        // host_now is one microsecond before the pulse.
        let early = later(rig.host_now(), Duration::from_micros(1501));
        let mut group = rig.next();
        if is_late {
            let frame = good(&mut group, 1);
            frame.received_ns = later(frame.received_ns, Duration::from_millis(20));
        }
        assert_eq!(rig.observe_group(group).faults, []);
        let time = if early_read { early } else { rig.host_now() };
        let reading = PulseReading {
            capture: rig.capture(),
            pulse_count: count,
            began: time,
            ended: time,
        };
        let fault = rig.selector.read_pulses(reading).unwrap();
        assert_eq!(
            fault.is_some(),
            contradicted,
            "late={is_late} early={early_read}"
        );
        if let Some(fault) = fault {
            assert!(fault.reason.starts_with(CONTRADICTION));
        }
    }
}

/// The program cannot have had these frames before the last ones, so the order of the
/// frames and the readings is not known.
#[test]
fn no_reading_proves_anything_after_a_receive_time_that_went_back() {
    let mut rig = unproven();
    let mut group = rig.next();
    let frame = good(&mut group, 1);
    frame.received_ns.0 -= 30_000_000;
    assert_eq!(rig.observe_group(group).faults.len(), 1);
    rig.reads = true;
    rig.groups(3);
    assert_eq!(rig.hand_over().unwrap_err(), Waiting::ForPairing);
    assert!(!rig.end());
    assert_eq!(rig.publish().1, SegmentOutcome::Valid);
}

/// Nobody knows whether the reading came before this frame. The next group is received later
/// than both.
#[test]
fn a_failed_frame_without_a_receive_time_delays_the_proof_by_a_group() {
    for has_receive_time in [true, false] {
        let mut rig = unproven();
        let mut group = rig.next();
        let failed = fail(&mut group, 1, DamageKind::Corrupt);
        failed.received_ns = failed.received_ns.filter(|_| has_receive_time);
        rig.reads = true;
        assert_eq!(rig.observe_group(group).faults.len(), 1);
        assert_eq!(rig.read_pulses(rig.pulses()), None);
        let mut proven_after = 0;
        while rig.hand_over().is_err() {
            assert_eq!(rig.observe().faults, []);
            proven_after += 1;
        }
        assert_eq!(proven_after, if has_receive_time { 1 } else { 2 });
    }
}

/// The transport counters are read from time to time, and their last reading did not come. It
/// could have shown a fault in every group since the one before.
#[test]
fn a_missing_last_reading_speaks_against_the_groups_since_the_one_before() {
    let mut rig = Rig::new(2, 1, 1, 2);
    let (slot, valid) = written(&mut rig);
    let groups_at_last_reading = rig.selector.received_groups();
    rig.groups(1);
    rig.trigger();
    rig.groups(1);
    rig.selector.stop();
    assert!(!rig.end());
    rig.fault("no last reading", groups_at_last_reading, AfterFault::Stop);
    assert!(rig.selector.clear_for_publication(slot, &valid).is_ok());
    let outcome = rig.publish().1;
    assert!(matches!(outcome, SegmentOutcome::Invalid { .. }));
    assert!(outcome.failure_cause().unwrap().contains("no last reading"));
}

/// The driver has counted a damaged image like every other one. If the program leaves it
/// out of the counts of the end, it seems to have more frames than there were.
#[test]
fn a_damaged_image_belongs_to_the_counts_of_the_end() {
    for is_counted in [true, false] {
        let mut rig = Rig::new(2, 1, 1, 1);
        let (slot, valid) = written(&mut rig);
        let mut group = rig.next();
        fail(&mut group, 1, DamageKind::Corrupt);
        assert_eq!(rig.observe_group(group).faults.len(), 1);
        rig.silent[1] = u64::from(!is_counted);
        assert_eq!(rig.end(), !is_counted);
        let clearance = rig.selector.clear_for_publication(slot, &valid);
        assert_eq!(clearance.is_ok(), is_counted);
    }
}

/// The program takes the reading before it stops the pulses and passes it on later.
#[test]
fn a_reading_from_before_the_stop_command_is_still_compared() {
    for is_before in [true, false] {
        let mut rig = Rig::new(2, 1, 1, 1);
        rig.reads = false;
        let count = rig.next_group;
        assert_eq!(rig.observe().faults, []);
        let mut time = rig.host_now();
        rig.stop_generator();
        if is_before {
            time.0 -= 1;
        }
        let reading = PulseReading {
            capture: rig.capture(),
            pulse_count: count,
            began: time,
            ended: time,
        };
        let fault = rig.selector.read_pulses(reading).unwrap();
        assert_eq!(fault.is_some(), is_before);
    }
}
