//! Named situations. The bounds are covered by the property tests.

use crate::simulator::{Camera, Rig};
use cam_recorder_timing::{
    AuditDecision, CameraTiming, Delivery, FrameMismatch, FrameRate, GroupStatus, PairingFault,
    PairingFaultCause, PairingMonitor, SegmentProof, judge_segment,
};

const MS: i64 = 1_000_000;

fn run(rig: &Rig) -> (PairingMonitor, Vec<GroupStatus>, Option<PairingFault>) {
    let mut monitor = rig.monitor();
    let mut seen = Vec::new();
    for group in rig.groups() {
        match monitor.observe(&group) {
            Ok(status) => seen.push(status),
            Err(fault) => return (monitor, seen, Some(fault)),
        }
    }
    (monitor, seen, None)
}

fn fault(rig: &Rig) -> PairingFault {
    run(rig).2.expect("a fault")
}

fn on_time(fault: &PairingFault) -> Vec<(u64, Vec<bool>)> {
    let groups = fault.groups.iter();
    groups
        .map(|g| (g.group, g.frames.iter().map(|f| f.on_time).collect()))
        .collect()
}

fn different(cameras: &[usize]) -> PairingFaultCause {
    PairingFaultCause::DifferentFrameTriggers {
        cameras: cameras.to_vec(),
    }
}

/// Two cameras at 200 Hz that delivered frames at these times.
fn observe_ms(a: &[f64], b: &[f64]) -> (PairingMonitor, Option<PairingFault>) {
    let timing = CameraTiming::new(3000.0, 4680.0).unwrap();
    let mut monitor = PairingMonitor::new(FrameRate::from_hz(200.0).unwrap(), &[timing; 2]);
    for (number, (a, b)) in (1..).zip(a.iter().zip(b)) {
        let delivery = |ms: f64| {
            Some(Delivery {
                number,
                timestamp_ns: Some((ms * 1e6) as u64),
            })
        };
        if let Err(fault) = monitor.observe(&[delivery(*a), delivery(*b)]) {
            return (monitor, Some(fault));
        }
    }
    (monitor, None)
}

#[test]
fn a_skip_that_looks_like_2_15_periods_is_found() {
    // Comparing whole intervals finds nothing here: 10.75 ms is no whole number
    // of periods, and every later interval is regular.
    let (monitor, fault) = observe_ms(
        &[5.0, 10.0, 15.0, 20.0, 25.0, 30.0, 35.0],
        &[5.0, 10.0, 20.75, 25.0, 30.0, 35.0, 40.0],
    );
    let fault = fault.unwrap();
    assert_eq!(fault.cause, different(&[1]));
    assert_eq!(monitor.confirmed_groups(), 2);
    assert_eq!(
        on_time(&fault),
        [(2, vec![true, false]), (3, vec![true, false])]
    );
    let late = fault.groups[0].frames[1];
    assert_eq!(late.interval_ns, Some(10_750_000));
    assert_eq!(late.lag_ns, Some(5_750_000));
    assert_eq!(fault.kind(), "frame-trigger-correspondence");
}

#[test]
fn a_skip_is_found_whatever_its_extra_delay() {
    for extra in [0, 600_000, 750_000, 1_500_000, 4 * MS] {
        let rig = Rig::at(
            200.0,
            vec![
                Camera::steady(12),
                Camera::steady(12).skipping(&[4]).deviating(5, extra),
            ],
        );
        let fault = fault(&rig);
        assert_eq!(fault.first_group(), 4, "{extra}");
        assert_eq!(fault.cause, different(&[1]), "{extra}");
    }
}

#[test]
fn an_isolated_delay_of_more_than_a_period_is_tolerated() {
    // The backlog makes the following frame 1 ms late as well.
    let rig = Rig::at(
        200.0,
        vec![
            Camera::steady(10),
            Camera::steady(10)
                .deviating(6, 5_970_000)
                .deviating(7, 1_000_000),
        ],
    );
    let (monitor, seen, fault) = run(&rig);
    assert_eq!(fault, None);
    assert_eq!(monitor.confirmed_groups(), 10);
    assert_eq!((seen[6].confirmed_groups, seen[6].late.len()), (6, 1));
    assert_eq!(
        (seen[6].late[0].camera, seen[6].late[0].lag_ns),
        (1, 5_970_000)
    );
    assert_eq!((seen[7].confirmed_groups, seen[7].late.len()), (8, 0));
}

#[test]
fn a_camera_that_misses_the_first_pulse_is_found_from_the_first_group_on() {
    let rig = Rig::at(
        100.0,
        vec![
            Camera::steady(6),
            Camera::steady(6).skipping(&[0]),
            Camera::steady(6),
        ],
    );
    let fault = fault(&rig);
    assert_eq!(fault.cause, different(&[1]));
    assert_eq!(
        on_time(&fault),
        [(0, vec![true, false, true]), (1, vec![true, false, true])]
    );
}

#[test]
fn a_delayed_first_group_does_not_hide_a_skip_in_it() {
    let delayed = Camera::steady(6).deviating(0, 9 * MS);
    let rig = Rig::at(
        100.0,
        vec![delayed.clone(), Camera::steady(6).skipping(&[0]), delayed],
    );
    let (monitor, seen, fault) = run(&rig);
    // Nothing looks wrong in the first group itself.
    assert_eq!((seen[0].late.len(), seen[0].confirmed_groups), (0, 0));
    assert_eq!(fault.unwrap().first_group(), 0);
    assert_eq!(monitor.confirmed_groups(), 0);
}

#[test]
fn unequal_cameras_are_held_to_the_same_rule() {
    let short = Camera {
        exposure_us: 1000.0,
        readout_us: 1577.0,
        ..Camera::steady(8)
    };
    // The frames of the second camera end 6.1 ms earlier, which is more than one
    // period.
    let good = Rig::at(200.0, vec![Camera::steady(8), short.clone()]);
    let (monitor, seen, fault) = run(&good);
    assert_eq!((monitor.confirmed_groups(), fault), (8, None));
    assert!(seen.iter().all(|status| status.late.is_empty()));

    for (skipping, rig) in [
        (0, vec![Camera::steady(8).skipping(&[3]), short.clone()]),
        (1, vec![Camera::steady(8), short.skipping(&[3])]),
    ] {
        let fault = self::fault(&Rig::at(200.0, rig));
        assert_eq!(fault.cause, different(&[skipping]));
        assert_eq!(fault.first_group(), 3);
    }
}

#[test]
fn a_pulse_that_all_cameras_skip_is_an_unexplained_interval() {
    let camera = Camera::steady(10).skipping(&[5]);
    let fault = fault(&Rig::at(200.0, vec![camera.clone(), camera]));
    assert_eq!(fault.cause, PairingFaultCause::UnexplainedInterval);
    assert_eq!(
        on_time(&fault),
        [(5, vec![false, false]), (6, vec![false, false])]
    );
}

#[test]
fn skips_of_two_cameras_right_after_each_other_do_not_cancel() {
    // From group 6 on both cameras show the same pulse again. Only group 5 is
    // torn, which a comparison between the cameras would take for jitter.
    let rig = Rig::at(
        200.0,
        vec![
            Camera::steady(12).skipping(&[5]),
            Camera::steady(12).skipping(&[6]),
        ],
    );
    let (monitor, _, fault) = run(&rig);
    assert_eq!(monitor.confirmed_groups(), 5);
    assert_eq!(on_time(&fault.unwrap())[0], (5, vec![false, true]));
}

#[test]
fn a_transfer_clock_that_starts_again_ends_the_run() {
    let mut rig_groups = Rig::at(200.0, vec![Camera::steady(6); 2]).groups();
    let mut monitor = Rig::at(200.0, vec![Camera::steady(6); 2]).monitor();
    for group in &rig_groups[..3] {
        monitor.observe(group).unwrap();
    }
    rig_groups[3][1].as_mut().unwrap().timestamp_ns = Some(12_345);
    let fault = monitor.observe(&rig_groups[3]).unwrap_err();
    assert_eq!(
        fault.cause,
        PairingFaultCause::ClockWentBack { cameras: vec![1] }
    );
    assert_eq!(on_time(&fault), [(3, vec![true, false])]);
    // Good groups afterwards do not repair the run.
    assert_eq!(monitor.observe(&rig_groups[4]), Err(fault));
    assert_eq!(monitor.confirmed_groups(), 3);
}

#[test]
fn a_missing_timestamp_is_never_accepted() {
    for (group, timestamp_ns) in [(0, None), (0, Some(0)), (4, None), (4, Some(0))] {
        let rig = Rig::at(200.0, vec![Camera::steady(6); 3]);
        let mut monitor = rig.monitor();
        let mut groups = rig.groups();
        groups[group][2].as_mut().unwrap().timestamp_ns = timestamp_ns;
        for good in &groups[..group] {
            monitor.observe(good).unwrap();
        }
        let fault = monitor.observe(&groups[group]).unwrap_err();
        assert_eq!(
            fault.reason(&["left", "right", "top"]),
            "imaWorx cannot verify Frame Trigger correspondence: missing FG timestamp for top"
        );
        // A single group proves nothing about its own frames.
        let known = group > 0;
        assert_eq!(on_time(&fault), [(group as u64, vec![known, known, false])]);
    }
}

#[test]
fn a_driver_that_lost_a_frame_is_reported_with_its_own_code() {
    let rig = Rig::at(200.0, vec![Camera::steady(6); 2]);
    let mut monitor = rig.monitor();
    let mut groups = rig.groups();
    groups[2][0].as_mut().unwrap().number += 1;
    monitor.observe(&groups[0]).unwrap();
    monitor.observe(&groups[1]).unwrap();
    let fault = monitor.observe(&groups[2]).unwrap_err();
    assert_eq!(
        fault.cause,
        PairingFaultCause::DeliveryNumber { cameras: vec![0] }
    );
    assert_eq!(fault.kind(), "delivery-id-discontinuity");
    assert_eq!(fault.groups[0].frames[0].previous_number, Some(2));

    // The same frame again is a repeated delivery and not a wrong clock.
    let mut monitor = rig.monitor();
    let mut groups = rig.groups();
    groups[2][0] = groups[1][0];
    monitor.observe(&groups[0]).unwrap();
    monitor.observe(&groups[1]).unwrap();
    let fault = monitor.observe(&groups[2]).unwrap_err();
    assert_eq!(fault.kind(), "delivery-id-discontinuity");
}

#[test]
fn an_incomplete_group_keeps_the_frames_that_were_on_time() {
    let rig = Rig::at(
        200.0,
        vec![
            Camera::steady(6),
            Camera::steady(6),
            Camera::steady(6).skipping(&[3]),
        ],
    );
    let groups = rig.groups();
    let observe_last = |missing: usize, last: usize| {
        let mut monitor = rig.monitor();
        for group in &groups[..last] {
            monitor.observe(group).unwrap();
        }
        let mut group = groups[last].clone();
        group[missing] = None;
        monitor.observe(&group).unwrap_err()
    };

    let missing = observe_last(1, 2);
    assert_eq!(
        missing.cause,
        PairingFaultCause::MissingCamera { cameras: vec![1] }
    );
    assert_eq!(on_time(&missing), [(2, vec![true, false, true])]);
    assert_eq!(missing.kind(), "acquisition-error");
    assert_eq!(
        missing.reason(&["left", "right", "top"]),
        "no frame before the capture deadline from right"
    );

    // The late camera cannot be judged without another group, so its frame is
    // not claimed either.
    let late = observe_last(1, 3);
    assert_eq!(late.cause, PairingFaultCause::UnexplainedInterval);
    assert_eq!(on_time(&late), [(3, vec![true, false, false])]);
}

#[test]
fn a_segment_is_published_only_on_confirmed_groups_or_an_agreeing_audit() {
    let agreed = AuditDecision::Agreed {
        pulses: 6,
        cameras: 2,
    };
    let mismatch = AuditDecision::Mismatch {
        pulses: 7,
        cameras: vec![FrameMismatch {
            camera: 1,
            received: 6,
        }],
    };

    // The last frame of the run is late and no group follows.
    let late_end = Camera::steady(6).deviating(5, 4 * MS);
    let (monitor, _, fault) = run(&Rig::at(200.0, vec![Camera::steady(6), late_end]));
    assert_eq!(fault, None);
    assert_eq!(judge_segment(4, &monitor, None), SegmentProof::Proven);
    assert_eq!(judge_segment(5, &monitor, None), SegmentProof::Open);
    assert_eq!(
        judge_segment(5, &monitor, Some(&agreed)),
        SegmentProof::Proven
    );
    for last_group in [4, 5] {
        assert_eq!(
            judge_segment(last_group, &monitor, Some(&mismatch)),
            SegmentProof::Refuted
        );
    }

    // The skip explains the mismatch, so an earlier segment stays valid.
    let skipping = Camera::steady(9).skipping(&[4]);
    let (monitor, _, _) = run(&Rig::at(200.0, vec![Camera::steady(9), skipping]));
    assert_eq!(
        judge_segment(3, &monitor, Some(&mismatch)),
        SegmentProof::Proven
    );
    assert_eq!(judge_segment(4, &monitor, None), SegmentProof::Refuted);
}

#[test]
fn a_skip_at_the_edge_of_the_bound_is_found() {
    // Every frame is as late as allowed, so the expected time is as well. The
    // frames after the skip are as early as allowed.
    let spread = PairingMonitor::jitter_bound_ns(FrameRate::from_hz(200.0).unwrap());
    let late = Camera {
        deviations: vec![spread; 8],
        ..Camera::steady(8)
    };
    let mut skipping = Camera::steady(8).skipping(&[4]);
    skipping.deviations[..4].fill(spread);
    let fault = fault(&Rig::at(200.0, vec![late, skipping]));
    assert_eq!(fault.cause, different(&[1]));
    assert_eq!(fault.first_group(), 4);
}

#[test]
fn frames_before_a_clock_failure_keep_what_was_known_about_them() {
    let rig = Rig::at(
        200.0,
        vec![Camera::steady(6), Camera::steady(6).deviating(3, 3 * MS)],
    );
    let mut monitor = rig.monitor();
    let mut groups = rig.groups();
    for frame in groups[4].iter_mut().flatten() {
        frame.timestamp_ns = None;
    }
    for group in &groups[..4] {
        monitor.observe(group).unwrap();
    }
    let fault = monitor.observe(&groups[4]).unwrap_err();
    assert_eq!(
        on_time(&fault),
        [(3, vec![true, false]), (4, vec![false, false])]
    );
}
