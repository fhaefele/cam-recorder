//! Where the windows of a segment lie, for every position of the trigger.

use crate::rig::*;
use cam_recorder_events::HostNanos;
use cam_recorder_segments::*;
use proptest::prelude::*;

#[test]
fn documented_windows() {
    // (pre, post, groups before the request, queued groups, frame numbers, boundary)
    let cases = [
        (1, 1, 1, 0, vec![1, 2], 1),
        (1, 1, 1, 1, vec![2, 3], 2),
        (0, 1, 1, 1, vec![3], 2),
        (2, 2, 2, 0, vec![1, 2, 3, 4], 2),
    ];
    for (pre, post, before, queued, ids, boundary) in cases {
        let mut rig = Rig::new(2, pre, post, 1);
        rig.groups(before);
        let request = rig.key_press();
        let now = rig.now();
        let Admission::Admitted(ticket) = rig.selector.request(request, now) else {
            panic!("refused with P={pre} and Q={post}");
        };
        rig.groups(queued);
        assert_eq!(answer(&rig.commit(ticket)), "accepted");
        rig.low();
        rig.groups(post as usize);
        let segment = rig.segment();
        assert_eq!(frame_ids(&segment), [ids.clone(), ids]);
        assert_eq!(segment.trigger.boundary.frame_ids, [boundary, boundary]);
        assert_eq!(segment.outcome, SegmentOutcome::Valid);
    }
}

proptest! {
    /// The request arrives after any number of groups and while any number of
    /// groups is still queued. The expected frames are taken from the recorded
    /// deliveries and not from the selector.
    #[test]
    fn the_trigger_frame_follows_the_last_group_before_the_commit(
        cameras in 1_usize..=4,
        pre in 0_u32..6,
        post in 1_u32..6,
        extra in 0_usize..8,
        queued in 0_usize..5,
        first_ids in prop::collection::vec(0_u64..1000, 4),
    ) {
        let mut rig = Rig::new(cameras, pre, post, 1);
        rig.skipped = first_ids[..cameras].to_vec();
        rig.groups((pre as usize).max(1) + extra);
        let request = rig.key_press();
        let detected = request.detected_ns;
        let now = rig.now();
        let Admission::Admitted(ticket) = rig.selector.request(request, now) else {
            panic!("an armed recorder refused the request");
        };
        rig.groups(queued);
        let committed_after = rig.next_group;
        let newest = rig.selector.boundary().unwrap().timestamp_ns;
        let decision = rig.commit(ticket);
        prop_assert_eq!(answer(&decision), "accepted");
        rig.low();
        for remaining in (0..post).rev() {
            prop_assert_eq!(rig.selector.hand_over().unwrap_err(), Waiting::ForSegment);
            let observed = rig.observe();
            prop_assert_eq!(observed == Observed::WindowComplete, remaining == 0);
        }
        rig.selector.confirm_groups(rig.next_group);

        let segment = rig.segment();
        prop_assert_eq!(&segment.outcome, &SegmentOutcome::Valid);
        prop_assert_eq!(segment.trigger.request.detected_ns, detected);
        prop_assert_eq!(segment.trigger.boundary.timestamp_ns, newest);
        prop_assert!(segment.trigger.committed_ns > newest);
        let groups: Vec<u64> =
            (committed_after - u64::from(pre)..committed_after + u64::from(post)).collect();
        for (camera, frames) in segment.cameras.iter().enumerate() {
            let images = frames.frames.iter().map(|frame| frame.image().unwrap().key);
            let expected = groups.iter().map(|&group| (1, camera, group));
            prop_assert!(images.eq(expected));
            let trigger = &frames.frames[pre as usize];
            prop_assert_eq!(
                trigger.frame_id().unwrap(),
                segment.trigger.boundary.frame_ids[camera] + 1
            );
            prop_assert!(trigger.received_ns > newest);
            prop_assert!(frames.accounting.missing_positions.is_empty());
        }
    }
}

#[test]
fn a_name_that_was_chosen_for_another_boundary_is_refused() {
    let mut rig = Rig::new(2, 1, 1, 1);
    rig.groups(1);
    let request = rig.key_press();
    let now = rig.now();
    let Admission::Admitted(ticket) = rig.selector.request(request, now) else {
        panic!("refused");
    };
    let commitment = rig.commitment();
    rig.groups(1);
    let decision = rig.selector.commit(ticket, commitment);
    assert_eq!(answer(&decision), "trigger-boundary-unavailable");
    rig.trigger();
    rig.groups(1);
    assert_eq!(frame_ids(&rig.segment()), [[2, 3], [2, 3]]);
}

#[test]
fn segments_never_share_frames_and_can_be_adjacent_without_a_pre_trigger_window() {
    let mut rig = Rig::new(2, 0, 2, 3);
    rig.groups(1);
    for expected in [[2, 3], [4, 5], [6, 7]] {
        rig.trigger();
        rig.groups(2);
        assert_eq!(frame_ids(&rig.segment()), [expected, expected]);
    }

    let mut rig = Rig::new(2, 2, 1, 2);
    rig.groups(2);
    rig.trigger();
    rig.groups(2);
    assert_eq!(rig.selector.state(), State::Filling);
    rig.groups(1);
    assert_eq!(rig.selector.state(), State::Armed);
    rig.trigger();
    rig.groups(1);
    assert_eq!(frame_ids(&rig.segment())[0], [1, 2, 3]);
    assert_eq!(frame_ids(&rig.segment())[0], [4, 5, 6]);
}

#[test]
fn a_group_that_cannot_follow_is_released_and_changes_nothing() {
    let mut rig = Rig::new(2, 1, 2, 1);
    rig.groups(1);
    rig.trigger();

    let mut skipped = rig.next();
    skipped.index += 1;
    let error = rig.selector.observe(skipped).unwrap_err();
    assert_eq!(
        error,
        InvalidGroup::Index {
            expected: 1,
            actual: 2
        }
    );

    rig.next_group = 1;
    let mut short = rig.next();
    short.frames.pop();
    let error = rig.selector.observe(short).unwrap_err();
    assert_eq!(
        error,
        InvalidGroup::CameraCount {
            expected: 2,
            actual: 1
        }
    );

    rig.next_group = 1;
    let mut old = rig.next();
    old.frames[1].received_ns = HostNanos(1011);
    let error = rig.selector.observe(old).unwrap_err();
    assert_eq!(error, InvalidGroup::ReceiveTime { camera: 1 });

    // The pre-trigger frame is the only image left.
    assert_eq!([rig.ledger.live(0), rig.ledger.live(1)], [1, 1]);
    rig.next_group = 1;
    rig.groups(2);
    assert_eq!(frame_ids(&rig.segment()), [[1, 2, 3], [1, 2, 3]]);
}

#[test]
fn a_window_that_was_damaged_during_the_decision_is_refused() {
    let mut rig = Rig::new(2, 2, 1, 1);
    rig.groups(2);
    let request = rig.key_press();
    let now = rig.now();
    let Admission::Admitted(ticket) = rig.selector.request(request, now) else {
        panic!("refused");
    };
    let mut group = rig.next();
    group.frames[0] = lost(LossKind::Dropped, None, 2000);
    group.frames[1].received_ns = HostNanos(2000);
    rig.selector.observe(group).unwrap();
    let mut group = rig.next();
    for frame in &mut group.frames {
        frame.received_ns = HostNanos(3000);
    }
    rig.selector.observe(group).unwrap();
    let decision = rig.commit(ticket);
    assert_eq!(answer(&decision), "trigger-boundary-unavailable");
}

/// Nothing is kept for a segment that cannot come.
#[test]
fn closing_admission_releases_the_history() {
    type Close = fn(&mut Rig);
    let closes: [Close; 4] = [
        |rig| rig.selector.stop(),
        |rig| rig.selector.begin_tuning().unwrap(),
        |rig| rig.selector.end_acquisition(Audit::Agreed),
        |rig| {
            let error = fault("cable");
            rig.selector
                .fault(error, Extent::Unknown, AfterFault::Recover);
        },
    ];
    for close in closes {
        let mut rig = Rig::new(2, 3, 1, 2);
        rig.groups(3);
        rig.trigger();
        rig.groups(1);
        // A writer still has the first segment.
        let handoff = rig.selector.hand_over().unwrap();
        rig.groups(2);
        close(&mut rig);
        rig.groups(1);
        assert_eq!([rig.ledger.live(0), rig.ledger.live(1)], [4, 4]);
        drop(handoff.segment);
        assert!(rig.ledger.is_empty());
    }
}

#[test]
fn a_damaged_group_never_becomes_history() {
    for pre in [0, 2] {
        let mut rig = Rig::new(2, pre, 1, 1);
        rig.groups(2);
        assert_eq!(rig.selector.state(), State::Armed);
        let mut group = rig.next();
        group.frames[1] = lost(LossKind::Corrupt, Some(3), 2000);
        rig.selector.observe(group).unwrap();
        assert_eq!(rig.selector.state(), State::Filling);
        assert_eq!(rig.selector.boundary(), None);
        assert!(rig.ledger.is_empty());
    }
}
