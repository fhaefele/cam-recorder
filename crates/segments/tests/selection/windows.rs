//! Where the windows of a segment lie, for every position of the trigger.

use crate::rig::*;
use cam_recorder_events::{Fault, FaultEvidence, HostNanos};
use cam_recorder_segments::*;
use proptest::prelude::*;

#[test]
fn documented_windows() {
    // (pre, post, groups before the request, queued groups, frame numbers, boundary)
    let cases = [
        (1, 1, 1, 0, vec![1, 2], 101),
        (1, 1, 1, 1, vec![2, 3], 102),
        (0, 1, 1, 1, vec![3], 102),
        (2, 2, 2, 0, vec![1, 2, 3, 4], 102),
    ];
    for (pre, post, before, queued, ids, boundary) in cases {
        let mut rig = Rig::new(2, pre, post, 1);
        rig.groups(before);
        let ticket = rig.admit();
        rig.groups(queued);
        assert_eq!(answer(&rig.commit(ticket)), "accepted");
        rig.low();
        rig.groups(post as usize);
        let (segment, outcome) = rig.publish();
        assert_eq!(frame_ids(&segment), [ids.clone(), ids]);
        assert_eq!(segment.trigger.boundary.frame_ids, [boundary, boundary]);
        assert_eq!(outcome, SegmentOutcome::Valid);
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
        let window = window(pre, post);
        let mut rig = Rig::unsettled(cameras, window, 1, true, 50.0);
        rig.lost_ids = first_ids[..cameras].to_vec();
        rig.settle();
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
            prop_assert_eq!(rig.hand_over().unwrap_err(), Waiting::ForSegment);
            let observed = rig.observe();
            prop_assert_eq!(observed.window_complete, remaining == 0);
        }

        let (segment, outcome) = rig.publish();
        prop_assert_eq!(outcome, SegmentOutcome::Valid);
        prop_assert_eq!(segment.trigger.request.detected_ns, detected);
        prop_assert_eq!(segment.trigger.boundary.timestamp_ns, newest);
        prop_assert!(segment.trigger.committed_ns > newest);
        let groups: Vec<u64> =
            (committed_after - u64::from(pre)..committed_after + u64::from(post)).collect();
        for (camera, frames) in segment.cameras().iter().enumerate() {
            let images = frames.frames.iter().map(|frame| frame.image.as_ref().unwrap().key);
            let expected = groups.iter().map(|&group| (1, group, camera));
            prop_assert!(images.eq(expected));
            let trigger = &frames.frames[pre as usize];
            prop_assert_eq!(
                trigger.frame_id,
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
    let ticket = rig.admit();
    let commitment = rig.commitment();
    rig.groups(1);
    let decision = rig.selector.commit(ticket, commitment);
    assert_eq!(answer(&decision), "trigger-boundary-unavailable");
    rig.trigger();
    rig.groups(1);
    assert_eq!(frame_ids(&rig.publish().0), [[2, 3], [2, 3]]);
}

/// The groups of every start are counted from 0, so equal numbers can come again.
#[test]
fn a_boundary_of_an_earlier_acquisition_is_refused() {
    let mut rig = Rig::new(2, 1, 1, 1);
    rig.groups(1);
    let old = rig.boundaries.last().unwrap().clone();
    rig.fault("cable", 0, AfterFault::Recover);
    assert!(!rig.end());
    rig.restart(window(1, 1)).unwrap();
    rig.settle();
    rig.groups(1);
    let now = rig.now();
    rig.selector.reopen(now).unwrap();
    let ticket = rig.admit();
    let mut commitment = rig.commitment();
    assert_eq!(commitment.boundary_group.numbers(), old.numbers());
    commitment.boundary_group = old;
    let decision = rig.selector.commit(ticket, commitment);
    assert_eq!(answer(&decision), "trigger-boundary-unavailable");
    rig.trigger();
}

#[test]
fn segments_never_share_frames_and_can_be_adjacent_without_a_pre_trigger_window() {
    let mut rig = Rig::new(2, 0, 2, 3);
    rig.groups(1);
    for expected in [[2, 3], [4, 5], [6, 7]] {
        rig.trigger();
        rig.groups(2);
        assert_eq!(frame_ids(&rig.publish().0), [expected, expected]);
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
    assert_eq!(frame_ids(&rig.publish().0)[0], [1, 2, 3]);
    assert_eq!(frame_ids(&rig.publish().0)[0], [4, 5, 6]);
}

/// The numbers of the groups say nothing about one that the program has lost, but
/// those of the frames do.
#[test]
fn a_group_that_never_arrives_is_a_gap_of_every_camera() {
    let mut rig = Rig::without_recovery(2, 1, 2, 1);
    rig.groups(1);
    rig.trigger();
    drop(rig.next());
    assert_eq!(rig.observe().faults.len(), 2);
    let _ = rig.observe();
    let (segment, outcome) = rig.publish();
    assert_eq!(frame_ids(&segment), [[1, 3, 4], [1, 3, 4]]);
    assert!(matches!(outcome, SegmentOutcome::Invalid { .. }));
}

#[test]
fn a_group_that_cannot_follow_ends_the_session() {
    type Change = fn(&mut Group<Image>);
    let cases: [(Change, &str); 2] = [
        (
            // Nobody can tell that the damaged frame is not one of the first camera.
            |group| {
                group.frames[1].as_mut().unwrap().image = Err(damage(DamageKind::Corrupt));
                drop(group.frames.remove(0));
            },
            "expected frames of 2 cameras but got 1",
        ),
        (
            |group| {
                let frame = group.frames[1].as_mut().unwrap();
                frame.received_ns = HostNanos(frame.received_ns.0 - 30_000_000);
            },
            "the receive time of frames went back for cam-green",
        ),
    ];
    for (change, reason) in cases {
        let mut rig = Rig::new(2, 1, 2, 1);
        rig.groups(1);
        rig.trigger();
        let mut group = rig.next();
        change(&mut group);
        let faults = rig.observe_group(group).faults;
        assert_eq!(
            faults,
            [Fault {
                reason: reason.into(),
                evidence: FaultEvidence::InvalidObservation {},
            }]
        );
        assert_eq!(rig.selector.state(), State::Stopping);
        let (segment, outcome) = rig.publish();
        assert_eq!(outcome.failure_cause().as_deref(), Some(reason));
        assert_eq!(
            outcome.losses().next(),
            Some(&Loss::Integrity(faults[0].clone()))
        );
        assert_eq!(frame_ids(&segment), [[1], [1]]);
        assert_eq!(rig.ledger.groups(), 1);
    }
}

/// The numbers of the frames give their order, not a clock that may be coarse.
#[test]
fn frames_of_a_camera_may_have_the_same_receive_time() {
    let mut rig = Rig::new(2, 1, 2, 1);
    rig.groups(1);
    rig.trigger();
    // The program is late and gets the frames of two groups at once.
    let mut first = rig.next();
    let second = rig.next();
    let times = second
        .frames
        .iter()
        .flatten()
        .map(|frame| frame.received_ns);
    for (frame, time) in first.frames.iter_mut().flatten().zip(times) {
        frame.received_ns = time;
    }
    assert_eq!(rig.observe_group(first).faults, []);
    assert_eq!(rig.observe_group(second).faults, []);
    assert_eq!(rig.publish().1, SegmentOutcome::Valid);
}

/// The host clock is no reason to hide what the driver lost.
#[test]
fn a_lost_frame_is_reported_even_if_the_receive_time_went_back() {
    let mut rig = Rig::new(3, 1, 2, 1);
    rig.groups(1);
    rig.trigger();
    rig.lose(1, 1);
    let mut group = rig.next();
    group.frames[0].as_mut().unwrap().received_ns = HostNanos(1);
    group.frames[2] = None;
    let faults = rig.observe_group(group).faults;
    let reasons: Vec<_> = faults.iter().map(|fault| &fault.reason).collect();
    assert_eq!(
        reasons,
        [
            "the receive time of frames went back for cam-red",
            "no frame before the capture deadline from cam-blue",
            "delivery identifier is not consecutive",
        ]
    );
    assert_eq!(rig.selector.state(), State::Stopping);
    let outcome = rig.publish().1;
    for fault in faults {
        assert!(
            outcome
                .losses()
                .any(|loss| *loss == Loss::Integrity(fault.clone()))
        );
    }
}

/// A key press can come while the queue still holds the damaged group.
#[test]
fn a_damaged_group_closes_admission_and_leaves_nothing_behind() {
    for (auto_recovery, state) in [(true, State::Recovering), (false, State::Stopping)] {
        for pre in [0, 2] {
            let mut rig = match auto_recovery {
                true => Rig::new(2, pre, 1, 1),
                false => Rig::without_recovery(2, pre, 1, 1),
            };
            rig.groups(2);
            assert_eq!(rig.selector.state(), State::Armed);
            let ticket = rig.admit();
            let mut group = rig.next();
            group.frames[1].as_mut().unwrap().image = Err(damage(DamageKind::Corrupt));
            assert_eq!(rig.observe_group(group).faults.len(), 1);
            assert_eq!(answer(&rig.commit(ticket)), "shutting-down");
            assert_eq!(rig.selector.state(), state);
            assert_eq!(rig.selector.boundary(), None);
            let _ = rig.observe();
            assert_eq!(rig.ledger.groups(), 0);
        }
    }
}

/// Nothing is kept for a segment that cannot come.
#[test]
fn closing_admission_releases_the_history() {
    type Close = fn(&mut Rig);
    let closes: [Close; 4] = [
        |rig| rig.selector.stop(),
        |rig| rig.selector.begin_tuning().unwrap(),
        |rig| assert!(!rig.end()),
        |rig| assert!(rig.fault("cable", 0, AfterFault::Recover)),
    ];
    for close in closes {
        let mut rig = Rig::new(2, 3, 1, 2);
        rig.groups(3);
        rig.trigger();
        rig.groups(1);
        // A writer still has the first segment.
        let handoff = rig.hand_over().unwrap();
        rig.groups(2);
        close(&mut rig);
        // After the end this is a fault, but nothing keeps the images either.
        let _ = rig.observe();
        assert_eq!([rig.ledger.live(0), rig.ledger.live(1)], [4, 4]);
        drop(handoff.segment);
        assert_eq!(rig.ledger.groups(), 0);
    }
}

/// The first groups after a start cannot be recorded. At 50 Hz these are five
/// and at 200 Hz seventeen.
#[test]
fn nothing_is_armed_or_recorded_before_the_pairing_check_has_settled() {
    for (hz, settling) in [(50.0, 5), (200.0, 17)] {
        for pre in [0, 2] {
            let mut rig = Rig::unsettled(2, window(pre, 1), 1, true, hz);
            for _ in 0..settling + pre {
                let request = rig.key_press();
                assert_eq!(answer(&rig.decide(request)), "not_armed");
                assert_eq!(rig.selector.state(), State::Filling);
                assert_eq!(
                    rig.ledger.groups() as u64,
                    rig.next_group.saturating_sub(settling.into())
                );
                rig.groups(1);
            }
            assert_eq!(rig.selector.state(), State::Armed);
            rig.trigger();
            rig.groups(1);
            let (segment, outcome) = rig.publish();
            assert_eq!(outcome, SegmentOutcome::Valid);
            assert_eq!(frame_ids(&segment)[0][0], 1);
        }
    }
}
