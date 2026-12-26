//! The groups that are held at once against the pool that the budget plans.

use crate::rig::*;
use cam_recorder_budget::Budget;
use cam_recorder_config::DeclaredSession;
use cam_recorder_model::SegmentWindow;
use cam_recorder_segments::*;
use std::collections::BTreeMap;

fn pool_slots(window: SegmentWindow, capacity: u64) -> usize {
    let text = format!(
        "schema_version = 2\n\
         [hardware]\nboard_serial = \"b7\"\nframe_rate_hz = 200\npulse_width_us = 5\n\
         [camera]\nroi = [0, 0, 64, 64]\n\
         [camera1]\nhardware_id = \"left\"\n[camera2]\nhardware_id = \"right\"\n\
         [recording]\ndirectory = \"/srv/takes\"\nrecording_capacity = {capacity}\n\
         pre_trigger_frames = {}\npost_trigger_frames = {}\n",
        window.pre_trigger_frames(),
        window.post_trigger_frames(),
    );
    let session = DeclaredSession::parse(text.as_bytes()).unwrap();
    let budget = Budget::new(session.settings(), &BTreeMap::new()).unwrap();
    budget.pool_slots().unwrap().get() as usize
}

/// The longest windows of a session with every slot in use: one segment is at a
/// writer, one waits, and one is still open because its last groups are as late
/// as the pairing check tolerates. Behind them is a full history.
#[test]
fn the_largest_session_stays_within_its_pool() {
    // Of the four groups that the budget adds, only the one that arrives is held
    // here. One is being filled, one is a grant and one is shown in the preview.
    const ELSEWHERE: usize = 3;
    for (pre, post) in [(12, 99_988), (99_999, 1), (0, 100_000)] {
        let window = window(pre, post);
        assert_eq!(window.total_frames(), SegmentWindow::MAX_FRAMES);
        let mut rig = Rig::unsettled(2, window, 3, true, 200.0);
        rig.settle();
        let mut handoffs = Vec::new();
        for number in 1..=3 {
            rig.groups(pre as usize);
            rig.trigger();
            rig.groups(post as usize - 1);
            // Sixteen groups, each closer to its pulse by a twentieth.
            rig.delays[0].extend((0..16).map(|n| 130 - 5 * n));
            rig.groups(1);
            if number == 1 {
                assert_eq!(rig.selector.hand_over().unwrap_err(), Waiting::ForPairing);
                rig.groups(16);
                handoffs.push(rig.selector.hand_over().unwrap());
            }
        }
        rig.groups(15);
        handoffs.push(rig.selector.hand_over().unwrap());
        assert_eq!(rig.selector.hand_over().unwrap_err(), Waiting::ForPairing);
        let request = rig.key_press();
        assert_eq!(answer(&rig.decide(request)), "writer_busy");
        rig.groups(pre as usize + 2);
        assert_eq!(rig.ledger.most_groups() + ELSEWHERE, pool_slots(window, 3));

        handoffs.push(rig.selector.hand_over().unwrap());
        for handoff in handoffs {
            assert_eq!(handoff.provisional_outcome, SegmentOutcome::Valid);
        }
        assert_eq!(rig.ledger.groups(), pre as usize);
    }
}
