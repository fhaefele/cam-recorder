//! The rejected requests that a recording lists.

use crate::rig::*;
use cam_recorder_events::{Decision, HostNanos, RejectionLimit, RequestSource};
use cam_recorder_segments::*;

fn reject(rig: &mut Rig, request: TriggerRequest) -> Option<RejectionLimit> {
    match rig.decide(request) {
        Decision::Rejected { limit, .. } => limit,
        Decision::Accepted { .. } => panic!("accepted"),
    }
}

#[test]
fn a_recording_lists_the_requests_before_its_handoff_in_order_of_detection() {
    let mut rig = Rig::new(2, 0, 1, 2);
    rig.groups(1);
    rig.trigger();
    for (detected, source) in [
        (2120, RequestSource::Keyboard),
        (2110, RequestSource::Keyboard),
        (2110, RequestSource::FrontGpi0),
    ] {
        let mut request = rig.key_press();
        request.detected_ns = HostNanos(detected);
        request.source = source;
        // All three are decided at the same time.
        let now = HostNanos(5000);
        let Admission::Refused(_) = rig.selector.request(request, now) else {
            panic!("admitted during a capture");
        };
    }
    rig.groups(1);
    let rejections = rig.publish().0.rejections;
    let rows = rejections.rows.iter();
    let rows: Vec<_> = rows
        .map(|row| (row.detected_ns.0, row.source.as_str(), row.reason.as_str()))
        .collect();
    assert_eq!(
        rows,
        [
            (2110, "front-gpi0", "capturing_post"),
            (2110, "keyboard", "capturing_post"),
            (2120, "keyboard", "capturing_post"),
        ]
    );

    rig.trigger();
    rig.groups(1);
    assert_eq!(rig.publish().0.rejections, Rejections::default());
}

#[test]
fn a_new_acquisition_starts_without_rejections() {
    let mut rig = Rig::new(2, 1, 1, 1);
    let request = rig.key_press();
    reject(&mut rig, request);
    rig.selector.fault(fault("cable"), 0, AfterFault::Recover);
    assert!(!rig.end());
    rig.restart(window(1, 1)).unwrap();
    rig.settle();
    rig.groups(1);
    let now = rig.now();
    rig.selector.reopen(now).unwrap();
    rig.trigger();
    rig.groups(1);
    assert_eq!(rig.publish().0.rejections.rows, []);
}

#[test]
fn requests_beyond_a_limit_are_only_counted() {
    type Change = fn(&mut TriggerRequest, usize);
    let different_inputs: Change = |request, n| {
        request.configured_input = format!("{n:04092}").into();
    };
    let different_routes: Change = |request, n| {
        request.route = Some(Route {
            validated: true,
            details_json: format!("{n:04092}").into(),
        });
    };
    let same_texts: Change = |_, _| {};
    let cases = [
        (different_inputs, 1024, RejectionLimit::ConfiguredInput),
        (different_routes, 1024, RejectionLimit::AcknowledgementRoute),
        (same_texts, MAX_REJECTION_ROWS, RejectionLimit::Rows),
    ];
    for (change, kept, limit) in cases {
        let mut rig = Rig::new(2, 0, 1, 1);
        rig.groups(1);
        rig.trigger();
        for n in 0..kept {
            let mut request = rig.key_press();
            change(&mut request, n);
            assert_eq!(reject(&mut rig, request), None, "request {n}");
        }
        let mut late = rig.key_press();
        change(&mut late, kept);
        assert_eq!(reject(&mut rig, late), Some(limit.clone()));
        // This one would fit, but the list is a prefix in decision order.
        let mut fits = rig.key_press();
        change(&mut fits, 0);
        assert_eq!(reject(&mut rig, fits), Some(limit.clone()));

        rig.groups(1);
        let (segment, outcome) = rig.publish();
        assert_eq!(segment.rejections.rows.len(), kept);
        assert_eq!(segment.rejections.omitted, 2);
        assert_eq!(segment.rejections.limit, Some(limit));
        assert!(outcome.is_valid());
    }
}
