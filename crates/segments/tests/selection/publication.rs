//! The outcome of a segment can change until it is published.

use crate::rig::*;
use cam_recorder_segments::*;

/// A segment with the frames 1 and 2 that is written while the cameras go on.
fn written(rig: &mut Rig) -> (Slot, SegmentOutcome) {
    rig.groups(1);
    rig.trigger();
    rig.groups(1);
    let handoff = rig.selector.hand_over().unwrap();
    assert_eq!(handoff.provisional_outcome, SegmentOutcome::Valid);
    (handoff.slot, handoff.provisional_outcome)
}

#[test]
fn an_audit_refutes_a_segment_that_is_being_written() {
    let mut rig = Rig::new(2, 1, 1, 1);
    let (slot, outcome) = written(&mut rig);
    let clearance = rig.selector.clear_for_publication(slot, &outcome).unwrap();
    assert_eq!(clearance.outcome(), &SegmentOutcome::Valid);

    // The publication failed. The camera skipped a pulse that no timestamp
    // shows.
    let slot = clearance.into_slot();
    rig.skipped[1] = 1;
    assert!(rig.end());
    let refusal = rig.selector.clear_for_publication(slot, &outcome);
    let NotCleared::Changed { slot, outcome } = refusal.unwrap_err() else {
        panic!("the outcome is known");
    };
    assert!(matches!(outcome, SegmentOutcome::Invalid { .. }));
    let clearance = rig.selector.clear_for_publication(slot, &outcome).unwrap();
    assert_eq!(clearance.recording_number(), 1);
    rig.selector.release(clearance.into_slot());
    assert_eq!(rig.selector.capacity().outstanding_segments, 0);
}

/// A frame that comes before its pulse shows that the expected time was wrong,
/// so what it had proven is open again until the audit.
#[test]
fn a_wrong_time_base_opens_a_proven_segment_again() {
    for audited in [true, false] {
        let mut rig = Rig::new(2, 1, 1, 1);
        let (slot, outcome) = written(&mut rig);
        rig.delays[1].push_back(-60);
        assert_eq!(rig.observe().faults.len(), 1);
        let refusal = rig.selector.clear_for_publication(slot, &outcome);
        let NotCleared::Undecided(slot) = refusal.unwrap_err() else {
            panic!("only the audit can decide");
        };
        let audit = match audited {
            true => Ok(rig.audit()),
            false => Err("no pulse count".into()),
        };
        assert!(!rig.selector.end_acquisition(audit));
        // The next acquisition says nothing about this segment.
        rig.restart(window(1, 1)).unwrap();
        rig.settle();
        match rig.selector.clear_for_publication(slot, &outcome) {
            Ok(clearance) => assert!(audited && clearance.outcome().is_valid()),
            Err(NotCleared::Changed { outcome, .. }) => {
                assert!(!audited);
                assert_eq!(
                    loss_texts(&outcome),
                    ["Frame Trigger correspondence could not be confirmed: no pulse count"]
                );
            }
            Err(NotCleared::Undecided(_)) => panic!("the acquisition is over"),
        }
    }
}

/// The same for a segment that the wrong time base ends. The groups that it
/// keeps are in doubt, not only the one that was taken away.
#[test]
fn what_a_wrong_time_base_leaves_of_a_segment_waits_for_the_audit() {
    let mut rig = Rig::new(2, 1, 3, 1);
    rig.groups(1);
    rig.trigger();
    rig.groups(1);
    rig.delays[1].push_back(-60);
    assert_eq!(rig.observe().faults.len(), 1);
    assert_eq!(rig.selector.hand_over().unwrap_err(), Waiting::ForPairing);
    assert!(!rig.selector.end_acquisition(Err("no pulse count".into())));
    let (segment, outcome) = rig.publish();
    assert_eq!(frame_ids(&segment), [[1, 2], [1, 2]]);
    let doubt = "Frame Trigger correspondence could not be confirmed: no pulse count";
    assert!(loss_texts(&outcome).contains(&doubt.to_owned()));
}
