//! Named situations. The bounds are covered by the property tests.

use std::{ops::Range, time::Instant};

use cam_recorder_timing::{
    AuditDecision, BoundaryReading, CameraDeliveries, CameraTiming, CaptureId, Delivery, FrameRate,
    GroupStatus, Inconclusive, InvalidSegment, MissingFrames, OtherCapture, PairingFault,
    PairingFaultCause, PairingMonitor, PulseRun, QuietBoundary, SegmentProof, Unsettled,
    UnsettledReason, WrongBoundary, capture_deadline,
};

use crate::simulator::{Camera, Deviation, Reading, Rig, Run};

const MS: i64 = 1_000_000;

/// First group that can be confirmed at 200 Hz.
const START: usize = 17;

fn play(rig: &Rig) -> (Run, Vec<GroupStatus>, Option<PairingFault>) {
    let mut run = rig.begin();
    let mut seen = Vec::new();
    for group in rig.groups() {
        match run.observe(&group) {
            Ok(status) => seen.push(status),
            Err(fault) => return (run, seen, Some(fault)),
        }
    }
    (run, seen, None)
}

fn fault(rig: &Rig) -> PairingFault {
    play(rig).2.expect("a fault")
}

fn confirmed(run: &Run) -> Range<usize> {
    let groups = run.pairing().confirmed();
    groups.start as usize..groups.end as usize
}

fn on_time(fault: &PairingFault) -> Vec<(usize, Vec<bool>)> {
    let groups = fault.groups.iter();
    groups
        .map(|g| {
            let on_time = g.frames.iter().map(|f| f.on_time).collect();
            (g.group as usize, on_time)
        })
        .collect()
}

fn different(cameras: &[usize]) -> PairingFaultCause {
    PairingFaultCause::DifferentFrameTriggers {
        cameras: cameras.to_vec(),
    }
}

/// A camera that misses exactly this many frames.
fn missing(camera: usize, frames: u64) -> MissingFrames {
    between(camera, frames, frames)
}

fn between(camera: usize, at_least: u64, at_most: u64) -> MissingFrames {
    MissingFrames {
        camera,
        at_least,
        at_most: Some(at_most),
    }
}

fn at_least(camera: usize, at_least: u64) -> MissingFrames {
    MissingFrames {
        camera,
        at_least,
        at_most: None,
    }
}

fn judge(groups: Range<usize>, run: &Run) -> SegmentProof {
    run.judge(groups.start as u64..groups.end as u64).unwrap()
}

fn judge_after_the_stop(groups: Range<usize>, run: &mut Run, rig: &Rig) -> SegmentProof {
    rig.stop(run);
    judge(groups, run)
}

/// Nothing is compared while pulses run, so only the counts at the stop decide.
fn without_readings(mut rig: Rig) -> Rig {
    rig.host.readings = Some(vec![]);
    rig
}

/// Judges groups after a stop at which nothing could be compared.
fn judge_without_counts(groups: Range<usize>, rig: &Rig) -> SegmentProof {
    let (mut run, _, _) = play(rig);
    run.stop_unsettled();
    judge(groups, &run)
}

/// Judges groups if this many frames were received up to the stop.
fn judge_with_counts(groups: Range<usize>, rig: &Rig, received: &[usize]) -> SegmentProof {
    let (mut run, _, _) = play(rig);
    rig.stop_with(&mut run, received);
    judge(groups, &run)
}

/// Two steady cameras at 200 Hz up to the given group, and a frame of each.
fn settled(groups: usize) -> (Run, [Delivery; 2]) {
    let rig = Rig::at(200.0, vec![Camera::steady(groups + 1); 2]);
    let mut run = rig.begin();
    let all = rig.groups();
    for group in &all[..groups] {
        run.observe(group).unwrap();
    }
    (run, [0, 1].map(|camera| all[groups][camera].unwrap()))
}

#[test]
fn a_skip_that_looks_like_2_15_periods_is_found() {
    // Comparing whole intervals finds nothing here: 10.75 ms is no whole number
    // of periods, and every later interval is regular.
    let skip = START + 2;
    let rig = Rig::at(
        200.0,
        vec![
            Camera::steady(START + 9),
            Camera::steady(START + 9)
                .skipping(&[skip])
                .deviating(skip + 1, 750_000),
        ],
    );
    let (run, _, fault) = play(&rig);
    let fault = fault.unwrap();
    assert_eq!(fault.cause, different(&[1]));
    assert_eq!(fault.missing, [missing(1, 1)]);
    assert_eq!(confirmed(&run), START..skip);
    // The lag still shrank by 0.15 periods once, so it takes one more group.
    assert_eq!(
        on_time(&fault),
        [skip, skip + 1, skip + 2].map(|group| (group, vec![true, false]))
    );
    let late = fault.groups[0].frames[1];
    assert_eq!(late.interval_ns, Some(10_750_000));
    assert_eq!(late.lag_ns, Some(5_750_000));
    assert_eq!(late.previous_number, Some(skip as u64));
    assert_eq!(fault.kind(), "frame-trigger-correspondence");
}

#[test]
fn a_skip_is_found_whatever_its_extra_delay() {
    let skip = START + 4;
    for (extra, groups) in [
        (0, 2),
        (200_000, 2),
        (600_000, 3),
        (1_500_000, 3),
        (4 * MS, 3),
    ] {
        let rig = Rig::at(
            200.0,
            vec![
                Camera::steady(START + 12),
                Camera::steady(START + 12)
                    .skipping(&[skip])
                    .deviating(skip + 1, extra),
            ],
        );
        let fault = fault(&rig);
        assert_eq!(fault.first_group() as usize, skip, "{extra}");
        assert_eq!(fault.groups.len(), groups, "{extra}");
        assert_eq!(fault.cause, different(&[1]), "{extra}");
        assert_eq!(fault.missing, [missing(1, 1)], "{extra}");
    }
}

/// Delays as seen on real cameras under load at 200 Hz: 5.97 ms that stay above
/// 0.5 ms for nine more frames, and a backlog that is transferred with 3.05 ms
/// between the frames.
fn draining_backlogs() -> [Vec<Deviation>; 2] {
    [
        (0..10).map(|n| 5_970_000 - n * 600_000).collect(),
        (0..4).map(|n| 5_970_000 - n * 1_950_000).collect(),
    ]
}

#[test]
fn a_backlog_that_drains_is_tolerated() {
    let first = START + 6;
    for (backlog, late) in draining_backlogs().into_iter().zip([6, 2]) {
        let rig = Rig::at(
            200.0,
            vec![
                Camera::steady(START + 30),
                Camera::steady(START + 30),
                Camera::steady(START + 30).delayed(first, backlog),
            ],
        );
        let (mut run, seen, fault) = play(&rig);
        assert_eq!(fault, None);
        // Nothing is confirmed while the camera is late, and everything after.
        for status in &seen[first..first + late] {
            assert_eq!(status.confirmed.end as usize, first);
            assert_eq!(status.late[0].camera, 2);
        }
        let resolved = &seen[first + late];
        assert_eq!(resolved.confirmed.end as usize, first + late + 1);
        assert_eq!(confirmed(&run), START..START + 30);
        assert_eq!(
            judge_after_the_stop(START..START + 30, &mut run, &rig),
            SegmentProof::Proven
        );
    }
}

#[test]
fn a_backlog_of_all_cameras_is_tolerated() {
    let drain = [2.5, 2.1, 1.7, 1.3, 0.9, 0.5, 0.1].map(|periods| (periods * 5e6) as i64);
    let camera = Camera::steady(START + 20).delayed(START + 3, drain);
    let (run, _, fault) = play(&Rig::at(200.0, vec![camera.clone(), camera]));
    assert_eq!(fault, None);
    assert_eq!(confirmed(&run).end, START + 20);
}

#[test]
fn a_skip_during_a_backlog_is_reported_from_the_first_doubtful_group() {
    let first = START + 6;
    for backlog in draining_backlogs() {
        for skip in first..first + 3 {
            let rig = Rig::at(
                200.0,
                vec![
                    Camera::steady(START + 40),
                    Camera::steady(START + 40)
                        .delayed(first, backlog.clone())
                        .skipping(&[skip]),
                ],
            );
            let (run, _, fault) = play(&rig);
            let fault = fault.unwrap();
            assert_eq!(fault.cause, different(&[1]));
            assert_eq!(fault.first_group() as usize, first);
            assert_eq!(confirmed(&run), START..first);
        }
    }
}

#[test]
fn a_delay_may_last_as_long_as_stated_and_no_longer() {
    for (hz, longest) in [(200.0, 16), (100.0, 8), (62.5, 5), (50.0, 4), (10.0, 4)] {
        // Shrinks as slowly as allowed and is still late in its last frame.
        let start = longest + 1;
        let first = start + 2;
        let end = start + 40;
        let period = FrameRate::from_hz(hz).unwrap().period_ns();
        let rig = |frames: usize| {
            let delay = (1..=frames as i64).rev();
            let delay = delay.map(|n| period * 52 / 100 + n * period / 20);
            let delayed = Camera::steady(end).delayed(first, delay);
            Rig::at(hz, vec![Camera::steady(end), delayed])
        };
        let (run, seen, fault) = play(&rig(longest));
        assert_eq!(fault, None, "{hz} Hz");
        let last_late = &seen[first + longest - 1];
        assert_eq!(last_late.confirmed.end as usize, first, "{hz} Hz");
        assert_eq!(confirmed(&run), start..end, "{hz} Hz");

        let (run, _, fault) = play(&rig(longest + 1));
        let fault = fault.unwrap();
        assert_eq!(fault.first_group() as usize, first, "{hz} Hz");
        assert_eq!(fault.groups.len(), longest + 1, "{hz} Hz");
        assert_eq!(confirmed(&run), start..first, "{hz} Hz");
    }
}

#[test]
fn a_delay_that_does_not_shrink_enough_is_a_fault() {
    let first = START + 2;
    // 250 us are needed. A generator that is slow by 200 ppm hides 1001 ns of them.
    for (step, tolerated) in [(248_999, true), (248_998, false)] {
        let delay = (0..3).map(|n| 3 * MS - n * step);
        let rig = Rig::at(
            200.0,
            vec![
                Camera::steady(START + 9),
                Camera::steady(START + 9).delayed(first, delay),
            ],
        );
        assert_eq!(play(&rig).2.is_none(), tolerated, "{step}");
    }
}

#[test]
fn a_delay_shrinks_against_its_pulses_and_not_against_the_applied_period() {
    // Both delays recover more than a twentieth of a period.
    for (slow_ppm, second) in [(100.0, 2_749_900), (200.0, 2_750_000)] {
        let delayed = Camera::steady(25).delayed(19, [3 * MS, second]);
        let mut rig = Rig::at(200.0, vec![Camera::steady(25), delayed]);
        rig.slow_ppm = slow_ppm;
        assert_eq!(play(&rig).2, None);
    }
}

#[test]
fn the_capture_deadline_waits_for_a_tolerated_delay() {
    // The first late frame comes 350 ms after the frame before it.
    let delay = [250 * MS, 180 * MS, 110 * MS, 40 * MS];
    let delayed = Camera::steady(15).delayed(6, delay);
    let rig = Rig::at(10.0, vec![Camera::steady(15), delayed]);
    assert_eq!(play(&rig).2, None);
    let deadline = capture_deadline(rig.rate(), &[rig.cameras[0].timing(); 2]);
    assert!(deadline.as_millis() >= 350);
}

#[test]
fn settling_and_tolerated_delays_follow_time_and_not_a_number_of_groups() {
    let groups = |hz| {
        let rate = FrameRate::from_hz(hz).unwrap();
        (
            PairingMonitor::longest_delay(rate),
            PairingMonitor::settling_groups(rate),
        )
    };
    for (hz, expected) in [
        (700.0, (16, 17)),
        (200.1, (16, 17)),
        (200.0, (16, 17)),
        (187.6, (16, 17)),
        (187.5, (15, 16)),
        (100.1, (9, 10)),
        (100.0, (8, 9)),
        (75.0, (6, 7)),
        (60.0, (5, 6)),
        (50.1, (5, 6)),
        (50.0, (4, 5)),
        (10.0, (4, 5)),
        (1.0, (4, 5)),
    ] {
        assert_eq!(groups(hz), expected, "{hz} Hz");
        let run = Rig::at(hz, vec![Camera::steady(1)]).begin();
        assert_eq!(run.pairing().confirmed(), expected.1..expected.1, "{hz} Hz");
    }
}

#[test]
fn settling_groups_are_never_confirmed_and_still_audited() {
    let rig = Rig::at(200.0, vec![Camera::steady(START + 3); 2]);
    let (mut run, seen, _) = play(&rig);
    for status in &seen[..START] {
        assert!(status.confirmed.is_empty(), "{status:?}");
    }
    assert_eq!(seen[START].confirmed, START as u64..START as u64 + 1);
    rig.stop(&mut run);
    let pulses = START as u64 + 3;
    assert_eq!(run.audit(), Some(&AuditDecision::Agreed { pulses }));
    assert_eq!(judge(START..START + 3, &run), SegmentProof::Proven);
    assert_eq!(
        run.judge(START as u64 - 1..pulses),
        Err(InvalidSegment::Settling)
    );
}

#[test]
fn a_pulse_that_all_cameras_skip_while_settling_is_only_seen_in_the_counts() {
    // Both cameras miss the same pulse before the time is known. The groups are
    // paired correctly, but the count proves that something was lost.
    let camera = Camera::steady(START + 20).skipping(&[0]);
    let rig = Rig::at(200.0, vec![camera.clone(), camera]);
    let (mut run, _, fault) = play(&rig);
    assert_eq!(fault, None);
    let segment = START..START + 9;
    assert_eq!(confirmed(&run), START..START + 19);
    assert_eq!(run.compared_groups(), 0);
    assert_eq!(judge(segment.clone(), &run), SegmentProof::Open);
    rig.stop(&mut run);
    assert!(run.has_contradiction());
    assert_eq!(judge(segment, &run), SegmentProof::Refuted);
}

#[test]
fn different_pulses_skipped_while_settling_need_the_counts() {
    // Each camera skips one pulse, so they belong together again afterwards.
    let second = Camera::steady(30).deviating(0, 18 * MS).skipping(&[1]);
    let rig = Rig::at(50.0, vec![Camera::steady(30).skipping(&[0]), second]);
    let (mut run, _, fault) = play(&rig);
    assert_eq!(fault, None);
    assert!(rig.is_torn(0));
    assert!(!confirmed(&run).any(|group| rig.is_torn(group)));
    assert_eq!(confirmed(&run), 5..29);
    assert_eq!(judge(5..9, &run), SegmentProof::Open);
    assert_eq!(
        judge_after_the_stop(5..9, &mut run, &rig),
        SegmentProof::Refuted
    );
}

/// The limit that the documentation of the monitor states. The frame of pulse 2 of
/// camera 0 would have had no time to arrive between the two delays.
#[test]
fn delays_that_leave_no_time_for_a_skipped_frame_can_hide_skips_while_settling() {
    let pulses = 30;
    let first = Camera::steady(pulses)
        .delayed(0, [34 * MS, 32 * MS])
        .skipping(&[2])
        .delayed(3, [18 * MS, 16 * MS, 14 * MS, 12 * MS]);
    let second = Camera::steady(pulses).skipping(&[0, 1]);
    let rig = Rig::at(50.0, vec![first, second]);
    let groups = rig.groups();
    let begin = || {
        let mut run = rig.begin();
        for group in &groups[..6] {
            run.observe(group).unwrap();
        }
        assert!(rig.is_torn(5) && confirmed(&run) == (5..6));
        assert_eq!(judge(5..6, &run), SegmentProof::Open);
        run
    };
    // The next frame of camera 0 is on time and takes the proof away.
    let mut run = begin();
    let fault = run.observe(&groups[6]).unwrap_err();
    assert_eq!(fault.cause, PairingFaultCause::WrongTimeBase);
    assert_eq!(judge(5..6, &run), SegmentProof::Open);
    assert_eq!(
        judge_after_the_stop(5..6, &mut run, &rig),
        SegmentProof::Refuted
    );
    // If both cameras stop delivering first, the counts at the stop do not show it.
    let mut run = begin();
    let _ = run.observe(&[None, None]);
    assert_eq!(confirmed(&run), 5..6);
    assert_eq!(judge(5..6, &run), SegmentProof::Open);
    rig.stop_with(&mut run, &[6, 6]);
    assert!(!run.has_contradiction());
    assert_eq!(judge(5..6, &run), SegmentProof::Open);
}

#[test]
fn a_camera_that_misses_an_early_pulse_is_found_despite_delays_of_the_others() {
    // The first frames of camera 0 are 2.5 and 3 ms late, so the first frames of
    // camera 1 look only half a period late although they show another pulse.
    let rig = Rig::at(
        200.0,
        vec![
            Camera::steady(START + 9).delayed(0, [2_500_000, 3 * MS]),
            Camera::steady(START + 9).skipping(&[0]),
        ],
    );
    let (run, _, fault) = play(&rig);
    assert_eq!(fault.unwrap().cause, different(&[1]));
    assert!(confirmed(&run).is_empty());

    let delayed = Camera::steady(START + 9).delayed(0, [9 * MS]);
    let rig = Rig::at(
        100.0,
        vec![
            delayed.clone(),
            Camera::steady(START + 9).skipping(&[0]),
            delayed,
        ],
    );
    // The first group looked fine and is measured again later.
    let fault = self::fault(&rig);
    assert_eq!(fault.cause, different(&[1]));
    assert_eq!(fault.first_group(), 0);
}

#[test]
fn a_wrong_time_base_blames_no_camera_and_is_not_an_excuse() {
    // Camera 0 is late for longer than any tolerated delay from the start on,
    // which hides that camera 1 skipped the first pulse.
    let long = START + 5;
    let sudden = vec![4_700_000; long];
    let gradual: Vec<_> = sudden
        .iter()
        .copied()
        .chain((1..9).map(|n| 4_700_000 - n * 500_000))
        .collect();
    for (delay, revealed) in [(sudden, long), (gradual, long + 4)] {
        let rig = Rig::at(
            200.0,
            vec![
                Camera::steady(START + 30).delayed(0, delay),
                Camera::steady(START + 30).skipping(&[0]),
            ],
        );
        let (mut run, _, fault) = play(&rig);
        let fault = fault.unwrap();
        assert_eq!(fault.cause, PairingFaultCause::WrongTimeBase);
        assert_eq!(fault.first_group() as usize, revealed);
        // Without a right time every camera may have skipped any number of pulses.
        assert_eq!(fault.missing, [at_least(0, 0), at_least(1, 0)]);
        assert!(
            on_time(&fault)
                .iter()
                .all(|(_, frames)| *frames == [false, false])
        );
        // The timestamps had confirmed wrong groups, which are not proven any
        // more. The audit does not accept this fault as the reason for the
        // missing frame.
        let segment = START..START + 2;
        assert!(rig.is_torn(START) && confirmed(&run).contains(&(START + 1)));
        assert_eq!(judge(segment.clone(), &run), SegmentProof::Open);
        assert_eq!(
            judge_without_counts(segment.clone(), &rig),
            SegmentProof::Open
        );
        assert_eq!(
            judge_after_the_stop(segment, &mut run, &rig),
            SegmentProof::Refuted
        );
    }
}

#[test]
fn a_complete_audit_proves_groups_before_a_wrong_time_base() {
    // Nothing is skipped, but both cameras are late for longer than tolerated.
    let end = START + 30;
    let camera = Camera::steady(end).delayed(0, vec![4_700_000; START + 5]);
    let rig = Rig::at(200.0, vec![camera.clone(), camera]);
    let (mut run, _, fault) = play(&rig);
    assert_eq!(fault.unwrap().cause, PairingFaultCause::WrongTimeBase);
    let segment = START..START + 4;
    assert_eq!(judge(segment.clone(), &run), SegmentProof::Open);
    assert_eq!(
        judge_after_the_stop(segment.clone(), &mut run, &rig),
        SegmentProof::Proven
    );
}

#[test]
fn a_skip_that_shows_up_too_late_is_not_an_excuse() {
    // Camera 0 is almost half a period late for longer than any tolerated delay
    // from the start on. That hides that camera 1 skipped the first pulse, until
    // the delay ends in two steps.
    let end = START + 5;
    let delay = vec![2_450_000; end].into_iter().chain([1_200_000]);
    let rig = Rig::at(
        200.0,
        vec![
            Camera::steady(START + 30).delayed(0, delay),
            Camera::steady(START + 30)
                .delayed(0, vec![-100_000; START + 30])
                .skipping(&[0]),
        ],
    );
    let (mut run, _, fault) = play(&rig);
    let fault = fault.unwrap();
    assert_eq!(fault.cause, different(&[1]));
    assert_eq!(fault.first_group() as usize, end);
    // One frame is missing, but not from the group that the fault points to. So the
    // expected time was wrong and limits nothing for camera 0 either.
    assert_eq!(fault.missing, [at_least(0, 0), at_least(1, 1)]);
    // That takes the proof away from the groups confirmed before.
    assert!(rig.is_torn(START));
    assert_eq!(judge(START..START + 1, &run), SegmentProof::Open);
    assert_eq!(
        judge_after_the_stop(START..START + 1, &mut run, &rig),
        SegmentProof::Refuted
    );
}

#[test]
fn a_lag_that_jumps_without_a_pause_of_the_camera_is_not_an_excuse() {
    // Camera 0 is 1 ms late for longer than any tolerated delay from the start
    // on. Camera 1 skips a pulse, which its early frames hide until one of them
    // comes 2.45 ms later than the one before. Its lag is then most of a period,
    // but the pulse was skipped long before.
    let skip = 5;
    let revealed = START + 2;
    let end = START + 30;
    let hidden = vec![-2_450_000; revealed - skip];
    let rig = Rig::at(
        200.0,
        vec![
            Camera::steady(end).delayed(0, vec![MS; revealed + 5]),
            Camera::steady(end)
                .delayed(0, vec![1_200_000; skip])
                .delayed(skip + 1, hidden)
                .skipping(&[skip]),
        ],
    );
    let (mut run, _, fault) = play(&rig);
    let fault = fault.unwrap();
    assert_eq!(fault.cause, different(&[1]));
    assert_eq!(fault.first_group() as usize, revealed);
    assert!(fault.groups[0].frames[1].lag_ns > Some(3_750_000));
    assert_eq!(fault.missing, [at_least(0, 0), at_least(1, 1)]);
    assert!(rig.is_torn(START));
    assert_eq!(
        judge_after_the_stop(START..START + 1, &mut run, &rig),
        SegmentProof::Refuted
    );
}

#[test]
fn a_skip_followed_by_a_constant_delay_is_counted_once() {
    let skip = START + 5;
    let mut skipping = Camera::steady(START + 30).skipping(&[skip]);
    for (extra, count) in [
        (1_200_000, missing(1, 1)),
        (2 * MS, missing(1, 1)),
        (3 * MS, between(1, 1, 2)),
    ] {
        skipping.deviations[skip..].fill(extra);
        let rig = Rig::at(200.0, vec![Camera::steady(START + 30), skipping.clone()]);
        let fault = fault(&rig);
        assert_eq!(fault.cause, different(&[1]));
        assert_eq!(fault.missing, [count], "{extra} ns");
    }
}

#[test]
fn unequal_cameras_are_held_to_the_same_rule() {
    let steady = || Camera::steady(START + 8);
    let short = Camera {
        exposure_us: 1000.0,
        readout_us: 1577.0,
        ..steady()
    };
    // The frames of the second camera end 6.1 ms earlier, which is more than one
    // period.
    let (run, seen, fault) = play(&Rig::at(200.0, vec![steady(), short.clone()]));
    assert_eq!((confirmed(&run).end, fault), (START + 8, None));
    assert!(seen.iter().all(|status| status.late.is_empty()));

    let skip = START + 3;
    for (skipping, cameras) in [
        (0, vec![steady().skipping(&[skip]), short.clone()]),
        (1, vec![steady(), short.skipping(&[skip])]),
    ] {
        let fault = self::fault(&Rig::at(200.0, cameras));
        assert_eq!(fault.cause, different(&[skipping]));
        assert_eq!(fault.first_group() as usize, skip);
    }
}

#[test]
fn a_pulse_that_all_cameras_skip_is_an_unexplained_interval() {
    let skip = START + 5;
    let camera = Camera::steady(START + 10).skipping(&[skip]);
    let rig = Rig::at(200.0, vec![camera.clone(), camera]);
    let (mut run, _, fault) = play(&rig);
    let fault = fault.unwrap();
    assert_eq!(fault.cause, PairingFaultCause::UnexplainedInterval);
    assert_eq!(
        on_time(&fault),
        [(skip, vec![false, false]), (skip + 1, vec![false, false])]
    );
    assert_eq!(fault.missing, [missing(0, 1), missing(1, 1)]);
    assert_eq!(
        judge_after_the_stop(START..skip, &mut run, &rig),
        SegmentProof::Proven
    );
}

#[test]
fn skips_of_two_cameras_right_after_each_other_do_not_cancel() {
    // After the second skip both cameras show the same pulse again. Only one
    // group is torn, which a comparison between the cameras would take for
    // jitter.
    let skip = START + 5;
    let rig = Rig::at(
        200.0,
        vec![
            Camera::steady(START + 12).skipping(&[skip]),
            Camera::steady(START + 12).skipping(&[skip + 1]),
        ],
    );
    let (run, _, fault) = play(&rig);
    assert_eq!(confirmed(&run).end, skip);
    assert_eq!(on_time(&fault.unwrap())[0], (skip, vec![false, true]));
}

#[test]
fn a_transfer_clock_that_starts_again_ends_the_run() {
    let at = START + 3;
    let (mut run, [left, mut right]) = settled(at);
    right.timestamp_ns = Some(12_345);
    let fault = run.observe(&[Some(left), Some(right)]).unwrap_err();
    assert_eq!(
        fault.cause,
        PairingFaultCause::ClockWentBack { cameras: vec![1] }
    );
    assert_eq!(on_time(&fault), [(at, vec![true, false])]);
    // Later groups do not repair the run.
    assert_eq!(run.observe(&[Some(left), Some(left)]), Err(fault));
    assert_eq!(confirmed(&run).end, at);
}

#[test]
fn a_missing_timestamp_is_never_accepted() {
    for (at, timestamp_ns) in [
        (0, None),
        (0, Some(0)),
        (START + 4, None),
        (START + 4, Some(0)),
    ] {
        let (mut run, [left, mut right]) = settled(at);
        right.timestamp_ns = timestamp_ns;
        let fault = run.observe(&[Some(left), Some(right)]).unwrap_err();
        assert_eq!(
            fault.reason(&["left", "right"]),
            "imaWorx cannot verify Frame Trigger correspondence: missing FG timestamp for right"
        );
        assert_eq!(on_time(&fault), [(at, vec![at > 0, false])]);
    }
}

#[test]
fn nothing_is_called_on_time_before_the_time_is_known() {
    // Camera 0 skips the first pulse. Camera 1 is almost as late in its first
    // frame, and its second one says nothing.
    let timing = CameraTiming::new(3000.0, 4680.0).unwrap();
    let mut run = PairingMonitor::new(FrameRate::from_hz(100.0).unwrap(), &[timing; 2]);
    let frame = |number, ms: u64| {
        Some(Delivery {
            number,
            timestamp_ns: Some(1_000_000_000 + ms * 1_000_000),
        })
    };
    run.observe(&[frame(1, 10), frame(1, 9)]).unwrap();
    let fault = run.observe(&[frame(2, 20), None]).unwrap_err();
    for (_, frames) in on_time(&fault) {
        assert_eq!(frames, [false, false]);
    }
}

#[test]
fn lost_and_repeated_deliveries_have_their_own_code() {
    let at = START + 2;
    let (mut lost, [left, right]) = settled(at);
    let jumped = Delivery {
        number: left.number + 2,
        ..left
    };
    let fault = lost.observe(&[Some(jumped), Some(right)]).unwrap_err();
    assert_eq!(fault.kind(), "delivery-id-discontinuity");
    assert_eq!(fault.missing, [missing(0, 2)]);
    let frame = fault.groups[0].frames[0];
    assert_eq!(frame.previous_number, Some(at as u64));
    assert_eq!(frame.delivery, Some(jumped));

    let (mut repeated, [left, _]) = settled(at);
    let (_, [_, before]) = settled(at - 1);
    let fault = repeated.observe(&[Some(left), Some(before)]).unwrap_err();
    assert_eq!(
        fault.cause,
        PairingFaultCause::DeliveryNumber { cameras: vec![1] }
    );
    // Its clock did not advance either, so nothing shows that a frame is missing.
    assert_eq!(fault.missing, []);
}

#[test]
fn a_camera_that_stops_delivering_is_an_acquisition_error() {
    let at = START + 2;
    let (mut run, [left, _]) = settled(at);
    let fault = run.observe(&[Some(left), None]).unwrap_err();
    assert_eq!(
        fault.cause,
        PairingFaultCause::MissingCamera { cameras: vec![1] }
    );
    assert_eq!(fault.kind(), "acquisition-error");
    assert_eq!(
        fault.reason(&["left", "right"]),
        "no frame before the capture deadline from right"
    );
    assert_eq!(on_time(&fault), [(at, vec![true, false])]);
}

#[test]
fn a_silent_camera_accounts_for_its_own_missing_frames_only() {
    let silent_from = START + 33;
    let all = silent_from + 10;
    let rig = Rig::at(200.0, vec![Camera::steady(all); 3]);
    let segment = START..START + 13;
    for (received, proof) in [
        ([all, silent_from, all], SegmentProof::Proven),
        ([all, silent_from + 4, all], SegmentProof::Proven),
        ([all - 1, silent_from, all], SegmentProof::Refuted),
        ([all, all, all - 1], SegmentProof::Refuted),
        ([all, all + 1, all], SegmentProof::Refuted),
    ] {
        let mut run = rig.begin();
        let mut groups = rig.groups();
        for group in &mut groups[silent_from..] {
            group[1] = None;
        }
        for group in &groups {
            let _ = run.observe(group);
        }
        assert_eq!(confirmed(&run), START..silent_from);
        rig.stop_with(&mut run, &received);
        assert_eq!(judge(segment.clone(), &run), proof, "{received:?}");
        // The silent group itself is never proven.
        assert_eq!(judge(START..silent_from + 1, &run), SegmentProof::Refuted);
    }
}

#[test]
fn an_incomplete_group_after_a_late_frame_leaves_the_interval_unexplained() {
    let late = START + 3;
    let rig = Rig::at(
        200.0,
        vec![
            Camera::steady(START + 6),
            Camera::steady(START + 6),
            Camera::steady(START + 6).skipping(&[late]),
        ],
    );
    let groups = rig.groups();
    // The late camera is missing in the next group, or another one in the same.
    for (last, absent) in [(late + 1, 2), (late, 1)] {
        let mut run = rig.begin();
        for group in &groups[..last] {
            run.observe(group).unwrap();
        }
        let mut group = groups[last].clone();
        group[absent] = None;
        let fault = run.observe(&group).unwrap_err();
        assert_eq!(fault.cause, PairingFaultCause::UnexplainedInterval);
        assert_eq!(fault.first_group() as usize, late);
        assert_eq!(on_time(&fault)[0], (late, vec![true, absent != 1, false]));
    }
}

#[test]
fn a_late_last_frame_needs_the_audit() {
    let last = START + 5;
    let late_end = Camera::steady(last + 1).deviating(last, 4 * MS);
    let rig = Rig::at(200.0, vec![Camera::steady(last + 1), late_end]);
    let (mut run, _, fault) = play(&rig);
    assert_eq!(fault, None);
    assert_eq!(judge(START..last, &run), SegmentProof::Proven);
    assert_eq!(judge(START..last + 1, &run), SegmentProof::Open);
    assert_eq!(
        judge_after_the_stop(START..last + 1, &mut run, &rig),
        SegmentProof::Proven
    );

    // The same timestamps, but the frame is late because it shows a later pulse.
    let skipping = Camera::steady(last + 2).skipping(&[last]);
    let rig = Rig::at(200.0, vec![Camera::steady(last + 2), skipping]);
    let (mut run, _, fault) = play(&rig);
    assert_eq!(fault, None);
    assert_eq!(
        judge_after_the_stop(START..last + 1, &mut run, &rig),
        SegmentProof::Refuted
    );
}

#[test]
fn counts_that_do_not_belong_to_the_groups_prove_nothing() {
    let last = START + 5;
    let late_end = Camera::steady(last + 1).deviating(last, 4 * MS);
    let rig = Rig::at(200.0, vec![Camera::steady(last + 1), late_end]);
    let mut shorter = Rig::at(200.0, vec![Camera::steady(last); 2]);
    shorter.capture = rig.capture;
    let (mut run, _, _) = play(&rig);
    shorter.stop(&mut run);
    assert_eq!(judge(START..last + 1, &run), SegmentProof::Refuted);
}

#[test]
fn a_final_reading_of_other_cameras_is_refused_and_a_right_one_still_decides() {
    // Camera 1 skips the last pulse, so nothing but the counts can show it.
    let all = START + 13;
    let skipping = Camera::steady(all).skipping(&[all - 1]);
    let rig = Rig::at(200.0, vec![Camera::steady(all), skipping]);
    // The comparison while pulses run has covered the groups before the skip, or nothing.
    for (rig, before, after) in [
        (rig.clone(), SegmentProof::Proven, SegmentProof::Proven),
        (
            without_readings(rig),
            SegmentProof::Open,
            SegmentProof::Refuted,
        ),
    ] {
        let segment = START..all - 1;
        let (mut run, _, _) = play(&rig);
        for counts in [&[all - 1; 3][..], &[all]] {
            let refused = run.try_to_stop(all, counts);
            assert_eq!(
                refused,
                Err(WrongBoundary::OtherCameras {
                    counted_cameras: counts.len(),
                    cameras: 2,
                })
            );
            assert_eq!(run.audit(), None);
            assert_eq!(judge(segment.clone(), &run), before);
        }
        assert_eq!(judge_after_the_stop(segment, &mut run, &rig), after);
        assert!(run.has_contradiction());
    }
}

#[test]
fn without_a_final_reading_exactly_the_compared_groups_stay_proven() {
    let all = START + 20;
    let mut rig = Rig::at(200.0, vec![Camera::steady(all); 2]);
    // The program stops reading long before the generator stops.
    let readings = (1..START as i64 + 5).map(|pulse| Reading::at(pulse * 5 * MS - 1000));
    rig.host.readings = Some(readings.collect());
    rig.host.latencies_ns = vec![0];
    let covered_until = |run: &Run| {
        let is_proven = |end: &usize| judge(START..*end, run) == SegmentProof::Proven;
        (START + 1..=all).take_while(is_proven).last()
    };
    let (mut run, _, _) = play(&rig);
    assert_eq!(confirmed(&run), START..all);
    let before = covered_until(&run);
    run.stop_unsettled();
    assert_eq!(covered_until(&run), before);
    assert_eq!(before, Some(run.compared_groups() as usize));
}

#[test]
fn readings_that_count_fewer_frames_than_were_observed_refute_the_run() {
    let rig = without_readings(Rig::at(200.0, vec![Camera::steady(40); 2]));
    let mut shorter = Rig::at(200.0, vec![Camera::steady(30); 2]);
    shorter.capture = rig.capture;
    let (mut run, _, _) = play(&rig);
    shorter.stop(&mut run);
    assert_eq!(run.audit(), Some(&AuditDecision::Agreed { pulses: 30 }));
    assert!(run.has_contradiction());
    assert_eq!(judge(START..40, &run), SegmentProof::Refuted);

    // One frame of one camera is enough, also if it is only observed after the stop.
    let groups = rig.groups();
    let mut run = rig.begin();
    for group in &groups[..30] {
        run.observe(group).unwrap();
    }
    shorter.stop(&mut run);
    assert_eq!(judge(START..30, &run), SegmentProof::Proven);
    let _ = run.observe(&[None, groups[30][1]]);
    assert!(run.has_contradiction());
    assert_eq!(judge(START..30, &run), SegmentProof::Refuted);
}

#[test]
fn frames_that_were_lost_or_not_observed_do_not_refute_the_run() {
    let segment = START..START + 10;
    let all = START + 20;
    let rig = Rig::at(200.0, vec![Camera::steady(all); 2]);
    // The program took the last frames from the driver but stopped before it had
    // observed them.
    let mut run = rig.begin();
    for group in &rig.groups()[..all - 5] {
        run.observe(group).unwrap();
    }
    rig.stop(&mut run);
    assert!(!run.has_contradiction());
    assert_eq!(judge(segment.clone(), &run), SegmentProof::Proven);

    // The driver lost a frame of camera 1, and later groups are still observed.
    let lost = START + 12;
    let mut groups = Rig::at(
        200.0,
        vec![Camera::steady(all), Camera::steady(all).skipping(&[lost])],
    )
    .groups();
    for group in &mut groups[lost..] {
        group[1].as_mut().unwrap().number += 1;
    }
    let mut run = rig.begin();
    for group in &groups {
        let _ = run.observe(group);
    }
    rig.stop_with(&mut run, &[all, all - 1]);
    assert!(!run.has_contradiction());
    assert_eq!(judge(segment, &run), SegmentProof::Proven);
}

#[test]
fn without_readings_only_the_stop_proves_a_segment() {
    let rig = without_readings(Rig::at(200.0, vec![Camera::steady(START + 9); 2]));
    let (mut run, _, _) = play(&rig);
    assert_eq!(confirmed(&run), START..START + 9);
    assert_eq!(judge(START..START + 9, &run), SegmentProof::Open);
    assert_eq!(
        judge_after_the_stop(START..START + 9, &mut run, &rig),
        SegmentProof::Proven
    );
}

#[test]
fn one_reading_serves_later_groups_until_the_rate_is_too_uncertain() {
    // It comes 1 us before a pulse and the frames end with the readout. That leaves one
    // period less 0.2 ms, 1 us and an eighth of the 1.3 ms since the last group. Every
    // group takes 1001 ns of that.
    let pulse = 3;
    // The second reading shows that the pulse has come.
    let readings = [-1000, 1000].map(|ns| Reading::at(pulse as i64 * 5 * MS + ns));
    let groups = pulse + 5100;
    let mut rig = Rig::at(200.0, vec![Camera::steady(groups); 2]);
    rig.host.readings = Some(readings.to_vec());
    let (run, _, _) = play(&rig);
    let compared = run.compared_groups() as usize;
    assert!((4600..4650).contains(&compared), "{compared}");
    assert_eq!(judge(START..compared, &run), SegmentProof::Proven);
    assert_eq!(judge(START..compared + 1, &run), SegmentProof::Open);
}

#[test]
fn a_counter_that_stands_still_refutes_the_run() {
    // Exposure and readout of the second case are too short to show it by their end.
    for exposure_us in [4000.0, 1.0] {
        let mut camera = Camera::steady(START + 9);
        (camera.exposure_us, camera.readout_us) = (exposure_us, 1.0);
        let mut rig = Rig::at(200.0, vec![camera; 2]);
        let stuck = |pulse: i64| Reading {
            counted: 12 * MS,
            ..Reading::at(pulse * 5 * MS - 1000)
        };
        rig.host.readings = Some((1..START as i64 + 9).map(stuck).collect());
        let (run, _, _) = play(&rig);
        assert!(run.has_contradiction());
        assert_eq!(judge(START..START + 9, &run), SegmentProof::Refuted);
    }
}

/// Reads just before every pulse and once this long after the pulse that would have
/// followed the last one. The program has the last frames 20 ms late, so that it gets
/// this reading before the last group, or it has them at once and stops before.
fn with_a_reading_after_the_last_pulse(rig: &mut Rig, late_ns: i64, stops_first: bool) {
    let pulses: Vec<_> = rig.pulses_ns().collect();
    let next = pulses.len() as i64 * 5 * MS;
    let readings = pulses.iter().map(|ns| ns - 1000).chain([next + late_ns]);
    rig.host.readings = Some(readings.map(Reading::at).collect());
    if !stops_first {
        rig.host.latencies_ns = vec![0; rig.groups().len()];
        *rig.host.latencies_ns.last_mut().unwrap() = 20 * MS;
    }
}

#[test]
fn a_reading_after_the_stop_proves_nothing() {
    let all = START + 20;
    // So short that the program has the last frames, and stops, before it reads.
    let mut camera = Camera::steady(all);
    (camera.exposure_us, camera.readout_us) = (1000.0, 500.0);
    let late = camera.clone().delayed(0, vec![5 * MS; all]);
    let rig = without_readings(Rig::at(200.0, vec![late, camera.skipping(&[0])]));
    let (mut run, _, _) = play(&rig);
    run.stop_generator();
    // The next pulse never came, and the counter then shows two that do not exist.
    let due = all as i64 * 5 * MS;
    run.read(&Reading::at(due + 2 * MS), all);
    run.read(&Reading::at(due + 3 * MS), all + 2);
    assert!(!confirmed(&run).is_empty());
    assert_eq!(judge(confirmed(&run), &run), SegmentProof::Open);
}

#[test]
fn a_reading_after_the_last_pulse_refutes_no_right_group() {
    for stops_first in [false, true] {
        let mut rig = Rig::at(200.0, vec![Camera::steady(40); 2]);
        with_a_reading_after_the_last_pulse(&mut rig, 10 * MS, stops_first);
        let (mut run, _, _) = play(&rig);
        rig.stop(&mut run);
        assert_eq!(run.audit(), Some(&AuditDecision::Agreed { pulses: 40 }));
        assert_eq!(judge(START..40, &run), SegmentProof::Proven);
    }
}

#[test]
fn a_reading_after_the_last_pulse_proves_no_wrong_group() {
    // Camera 0 is always one period late, which hides that camera 1 skipped pulse 0.
    for stops_first in [false, true] {
        let late = Camera::steady(40).delayed(0, vec![5 * MS; 40]);
        let mut rig = Rig::at(200.0, vec![late, Camera::steady(40).skipping(&[0])]);
        with_a_reading_after_the_last_pulse(&mut rig, 2 * MS, stops_first);
        let (mut run, _, fault) = play(&rig);
        assert_eq!(fault, None);
        assert!(rig.is_torn(START) && confirmed(&run).contains(&(START + 1)));
        assert_eq!(judge(START..START + 1, &run), SegmentProof::Open);
        rig.stop(&mut run);
        assert_eq!(judge(START..START + 1, &run), SegmentProof::Refuted);
    }
}

/// Pulses that camera 0 does not get, as if single packets were lost on its link. The
/// frame after the gap comes a little late and its number continues.
fn losing_triggers(pulses: usize, lost: &[usize]) -> Rig {
    let jitter = |phase: usize| (0..pulses).map(move |pulse| (pulse * 7 + phase) as i64 % 11);
    let camera = |phase| Camera::steady(pulses).delayed(0, jitter(phase).map(|n| n * 25_000));
    let late = lost.iter().map(|&pulse| pulse + 1);
    let left = late.filter(|&pulse| pulse < pulses);
    let left = left.fold(camera(0), |camera, pulse| camera.deviating(pulse, 380_000));
    Rig::at(200.0, vec![left.skipping(lost), camera(5)])
}

#[test]
fn a_second_lost_trigger_discards_no_group_before_the_first() {
    let rig = losing_triggers(60, &[30, 50]);
    let (mut run, _, fault) = play(&rig);
    let fault = fault.unwrap();
    assert_eq!(fault.cause, different(&[0]));
    assert_eq!(fault.first_group(), 30);
    assert_eq!(fault.missing, [missing(0, 1)]);
    assert_eq!(judge(START..30, &run), SegmentProof::Proven);
    rig.stop(&mut run);
    assert_eq!(judge(START..30, &run), SegmentProof::Proven);
    assert_eq!(judge(START..31, &run), SegmentProof::Refuted);
    assert!(!run.has_contradiction());
    // Too many frames cannot be explained by anything that happened later.
    let (mut run, _, _) = play(&rig);
    rig.stop_with(&mut run, &[58, 61]);
    assert_eq!(judge(START..30, &run), SegmentProof::Refuted);
}

#[test]
fn a_second_lost_trigger_refutes_what_no_reading_has_covered() {
    let rig = without_readings(losing_triggers(60, &[30, 50]));
    let (mut run, _, _) = play(&rig);
    rig.stop(&mut run);
    assert!(run.has_contradiction());
    assert_eq!(judge(START..30, &run), SegmentProof::Refuted);
}

#[test]
fn a_frame_that_never_came_is_a_fault_only_if_its_group_is_passed_on() {
    let rig = losing_triggers(40, &[39]);
    for passes_last_group in [false, true] {
        let (mut run, _, fault) = play(&rig);
        assert_eq!(fault, None);
        if passes_last_group {
            let timestamp_ns = Some(rig.timestamps_ns()(&rig.cameras[1], 39));
            let last = Delivery {
                number: 40,
                timestamp_ns,
            };
            let fault = run.observe(&[None, Some(last)]).unwrap_err();
            assert_eq!(fault.first_group(), 39);
        }
        rig.stop(&mut run);
        assert_eq!(judge(START..39, &run), SegmentProof::Proven);
        assert_eq!(run.has_contradiction(), !passes_last_group);
    }
}

#[test]
fn a_baseline_of_other_cameras_or_another_capture_is_refused() {
    let timing = Camera::steady(1).timing();
    let reading = |capture| BoundaryReading {
        capture,
        pulse_count: 0,
        cameras: vec![CameraDeliveries {
            received: 0,
            queued: 0,
        }],
    };
    let settled = |earlier, later| QuietBoundary::settled(&reading(earlier), reading(later));
    let (own, other) = (CaptureId(8), CaptureId(7));
    assert_eq!(
        settled(other, own),
        Err(Unsettled {
            capture: own,
            reason: UnsettledReason::DifferentCaptures { earlier: other },
        })
    );
    let rate = FrameRate::from_hz(200.0).unwrap();
    let begin = |cameras: &[CameraTiming], capture| {
        let baseline = settled(capture, capture).unwrap();
        PulseRun::begin(own, rate, cameras, baseline, Instant::now()).err()
    };
    assert_eq!(begin(&[timing], own), None);
    let error = begin(&[timing; 2], own).unwrap();
    assert_eq!(
        error.to_string(),
        "the frame counts are for 1 cameras, not for 2"
    );
    assert_eq!(
        begin(&[timing], other),
        Some(WrongBoundary::OtherCapture(OtherCapture {
            expected: own,
            received: other,
        }))
    );
}

#[test]
fn a_stop_decides_once_and_only_about_its_own_run() {
    // With the counts of the previous run the last group would be proven, because
    // both have the same number of groups.
    let previous = Rig::at(200.0, vec![Camera::steady(23); 2]);
    let (mut run, _, _) = play(&previous);
    assert_eq!(
        judge_after_the_stop(22..23, &mut run, &previous),
        SegmentProof::Proven
    );
    let skipping = Camera::steady(24).skipping(&[22]);
    let current = Rig::at(200.0, vec![Camera::steady(24), skipping]);
    let (mut run, _, _) = play(&current);
    assert!(current.is_torn(22));
    previous.stop(&mut run);
    assert_eq!(run.audit(), None);
    assert_eq!(judge(22..23, &run), SegmentProof::Open);
    // Readings that did not settle leave the question open for later ones.
    run.stop_unsettled();
    assert_eq!(judge(22..23, &run), SegmentProof::Open);
    assert_eq!(
        judge_after_the_stop(22..23, &mut run, &current),
        SegmentProof::Refuted
    );
    previous.stop(&mut run);
    run.stop_unsettled();
    assert_eq!(judge(22..23, &run), SegmentProof::Refuted);
}

#[test]
fn a_segment_cannot_be_judged_by_another_run() {
    // Both runs have received a group of this number, and it is right in one of them.
    let skipping = Camera::steady(24).skipping(&[22]);
    let first = Rig::at(200.0, vec![Camera::steady(24), skipping]);
    let second = Rig::at(200.0, vec![Camera::steady(23); 2]);
    let (mut run, _, _) = play(&first);
    let (other_run, _, _) = play(&second);
    let segment = run.segment(22..23);
    assert!(first.is_torn(22));
    first.stop(&mut run);
    assert_eq!(run.judge_segment(&segment), Ok(SegmentProof::Refuted));
    let other = OtherCapture {
        expected: second.capture,
        received: first.capture,
    };
    assert_eq!(
        other_run.judge_segment(&segment),
        Err(InvalidSegment::OtherCapture(other))
    );
    assert_eq!(judge(22..23, &other_run), SegmentProof::Proven);
    // Groups of two runs make no segment.
    assert!(other_run.segment(20..21).through(&segment).is_err());
}

#[test]
fn a_boundary_of_another_capture_that_did_not_settle_changes_nothing() {
    let (mut run, _) = settled(START + 5);
    let own = run.segment(0..1).capture();
    let other = CaptureId(u64::MAX);
    let refused = Err(WrongBoundary::OtherCapture(OtherCapture {
        expected: own,
        received: other,
    }));
    let queued = UnsettledReason::FramesQueued { camera: 0 };
    let mixed = UnsettledReason::DifferentCaptures { earlier: other };
    for (capture, reason) in [(other, queued), (own, mixed)] {
        assert_eq!(run.give_up(Unsettled { capture, reason }), refused);
        assert_eq!(run.audit(), None);
    }
}

#[test]
fn a_delay_while_settling_sets_no_limit_for_another_cameras_loss() {
    // The first frames of camera 0 make the frames of camera 1 look one pulse late.
    let delayed = Camera::steady(12).delayed(0, [18 * MS, 16 * MS]);
    let rig = Rig::at(50.0, vec![delayed, Camera::steady(12).skipping(&[0, 1])]);
    let (mut run, _, fault) = play(&rig);
    assert_eq!(fault.unwrap().missing, [at_least(0, 0), at_least(1, 1)]);
    rig.stop(&mut run);
    assert!(!run.has_contradiction());
}

#[test]
fn the_pause_of_a_camera_limits_its_missing_frames_as_well_as_its_lag() {
    // The frames after the skip lag by 1.6 periods, which leaves room for two skips. But
    // the frame before it was already 2 ms late, so the pause is only 1.2 periods.
    let skip = START + 23;
    let camera = Camera::steady(START + 63).delayed(skip - 1, [2 * MS, 0, 3 * MS, 3 * MS, 3 * MS]);
    let cameras = vec![Camera::steady(START + 63), camera.skipping(&[skip])];
    let fault = fault(&Rig::at(200.0, cameras));
    assert!(fault.groups.last().unwrap().frames[1].lag_ns >= Some(8 * MS));
    assert_eq!(fault.missing, [missing(1, 1)]);
}

#[test]
fn a_clock_that_fails_hides_no_loss_of_another_camera() {
    let at = START + 3;
    for clock in [None, Some(0), Some(12_345)] {
        for (received, proof) in [
            (at + 3, SegmentProof::Proven),
            (at + 4, SegmentProof::Refuted),
        ] {
            let (mut run, [mut left, mut right]) = settled(at);
            left.timestamp_ns = clock;
            right.number += 1;
            right.timestamp_ns = right.timestamp_ns.map(|ns| ns + 5_000_000);
            let fault = run.observe(&[Some(left), Some(right)]).unwrap_err();
            assert_eq!(fault.missing, [missing(1, 1)]);
            run.stop_counted(at + 4, &[at + 4, received], false);
            assert_eq!(judge(START..at, &run), proof, "{clock:?}");
        }
    }
}

/// Timestamps that say nothing, from the one of the frame before.
fn unusable_clocks() -> [fn(Option<u64>) -> Option<u64>; 4] {
    [
        |_| None,
        |_| Some(0),
        |before| before,
        |before| before.map(|ns| ns - 1),
    ]
}

#[test]
fn a_loss_without_a_usable_clock_excuses_no_more_than_itself() {
    // A skip in the same place stays unnoticed. But so does one that was hidden long
    // before, and then the groups in between are wrong.
    let at = START + 3;
    for clock in unusable_clocks() {
        let (mut run, [left, mut right]) = settled(at);
        let (_, [_, before]) = settled(at - 1);
        right.number += 1;
        right.timestamp_ns = clock(before.timestamp_ns);
        let fault = run.observe(&[Some(left), Some(right)]).unwrap_err();
        assert_eq!(fault.missing, [missing(1, 1)]);
    }
}

#[test]
fn an_unusable_clock_does_not_excuse_a_skip_that_was_hidden_before() {
    // Camera 0 is one period late from the start on, which hides that camera 1 skipped
    // pulse 0. Then the clock of camera 1 fails.
    let failing = START + 13;
    let late = Camera::steady(failing + 2).delayed(0, vec![5 * MS; failing + 2]);
    let skipping = Camera::steady(failing + 2).skipping(&[0]);
    let rig = Rig::at(200.0, vec![late, skipping]);
    let mut groups = rig.groups();
    let before = groups[failing - 1][1].unwrap().timestamp_ns;
    for clock in unusable_clocks() {
        groups[failing][1].as_mut().unwrap().timestamp_ns = clock(before);
        let mut run = rig.begin();
        for group in &groups[..failing] {
            run.observe(group).unwrap();
        }
        let fault = run.observe(&groups[failing]).unwrap_err();
        assert!(fault.keeps_confirmed);
        assert_eq!(fault.missing, []);
        assert!(rig.is_torn(START) && confirmed(&run).contains(&START));
        assert_eq!(
            judge_after_the_stop(START..failing, &mut run, &rig),
            SegmentProof::Refuted
        );
    }
}

#[test]
fn a_counter_that_may_have_wrapped_unnoticed_still_shows_an_impossible_agreement() {
    // 164 s without a reading allow for one more wrap.
    for skipped in [&[][..], &[0]] {
        let camera = Camera::steady(32_800).skipping(skipped);
        let rig = without_readings(Rig::at(200.0, vec![camera; 2]));
        let (mut run, _, fault) = play(&rig);
        assert_eq!(fault, None);
        rig.stop(&mut run);
        assert!(matches!(
            run.audit(),
            Some(AuditDecision::Inconclusive(Inconclusive::PulseCount(_)))
        ));
        assert_eq!(run.has_contradiction(), !skipped.is_empty());
    }
}

#[test]
fn only_a_fault_that_accounts_for_the_missing_frames_excuses_a_mismatch() {
    let steady = || Camera::steady(START + 60);
    let skip = START + 40;
    let before = START..START + 20;
    let judged = |cameras: Vec<Camera>| {
        let rig = Rig::at(200.0, cameras);
        let judged = [rig.clone(), without_readings(rig)].map(|rig| {
            let (mut run, _, fault) = play(&rig);
            assert_eq!(fault.unwrap().missing, [missing(1, 1)]);
            judge_after_the_stop(before.clone(), &mut run, &rig)
        });
        // What was compared before the fault does not depend on what is missed later.
        assert_eq!(judged[0], SegmentProof::Proven);
        judged[1]
    };
    let skipping = steady().skipping(&[skip]);
    assert_eq!(judged(vec![steady(), skipping.clone()]), SegmentProof::Open);
    // A second pulse is missing that nothing explains.
    assert_eq!(
        judged(vec![steady(), steady().skipping(&[skip, skip + 9])]),
        SegmentProof::Refuted
    );
    // A frame of another camera is missing as well.
    assert_eq!(
        judged(vec![steady().skipping(&[skip + 9]), skipping]),
        SegmentProof::Refuted
    );
}

/// The groups before a single skip stay proven, with and without the audit.
fn assert_earlier_groups_stay_proven(rig: &Rig, case: &str) -> PairingFault {
    let (mut run, _, fault) = play(rig);
    let segment = START..START + 13;
    assert!(!segment.clone().any(|group| rig.is_torn(group)));
    assert_eq!(judge(segment.clone(), &run), SegmentProof::Proven, "{case}");
    assert_eq!(
        judge_after_the_stop(segment, &mut run, rig),
        SegmentProof::Proven,
        "{case}"
    );
    fault.unwrap()
}

#[test]
fn a_pulse_that_all_cameras_skip_refutes_nothing_before_it() {
    // The lag of camera 1 still shrinks when camera 0 proves the skip.
    let skip = START + 23;
    let camera = Camera::steady(START + 63).skipping(&[skip]);
    for (hz, later) in [(200.0, 250_000), (200.0, 2 * MS), (700.0, 80_000)] {
        let second = camera.clone().deviating(skip + 1, later);
        let rig = Rig::at(hz, vec![camera.clone(), second]);
        let fault = assert_earlier_groups_stay_proven(&rig, &format!("{hz} Hz, {later} ns"));
        assert_eq!(fault.cause, PairingFaultCause::UnexplainedInterval);
        assert_eq!(fault.missing, [missing(0, 1), between(1, 0, 1)]);
    }
}

/// Camera 1 skips the pulse `into` frames into the largest measured backlog.
fn skip_during_the_measured_backlog(into: usize) -> Rig {
    let first = START + 23;
    let camera = Camera::steady(START + 63)
        .delayed(first, (0..9).map(|n| 5_970_000 - n * 600_000))
        .skipping(&[first + into]);
    Rig::at(200.0, vec![Camera::steady(START + 63), camera])
}

/// Camera 1 skips pulse 40, and its frame of pulse `at` deviates.
fn jitter_next_to_a_skip(hz: f64, at: usize, ns: i64) -> Rig {
    let camera = Camera::steady(START + 63).skipping(&[40]);
    let camera = camera.deviating(at, ns);
    Rig::at(hz, vec![Camera::steady(START + 63), camera])
}

#[test]
fn a_skip_during_a_backlog_refutes_nothing_before_it() {
    let mut counts = Vec::new();
    for into in 0..7 {
        let rig = skip_during_the_measured_backlog(into);
        let fault = assert_earlier_groups_stay_proven(&rig, &format!("{into} frames into it"));
        assert_eq!(fault.cause, different(&[1]));
        counts.push(fault.missing);
    }
    // A delay of one more period cannot be told from a second skip.
    assert!(counts.contains(&vec![between(1, 1, 2)]));
    assert!(counts.contains(&vec![missing(1, 1)]));
}

#[test]
fn jitter_next_to_a_skip_refutes_nothing_before_it() {
    for (hz, at, ns) in [
        (200.0, 39, 1_300_000),
        (700.0, 39, 370_000),
        (200.0, 41, -700_000),
        (700.0, 41, -200_000),
    ] {
        let case = format!("{hz} Hz, pulse {at} by {ns} ns");
        let fault = assert_earlier_groups_stay_proven(&jitter_next_to_a_skip(hz, at, ns), &case);
        assert_eq!(fault.missing, [missing(1, 1)], "{case}");
    }
}

/// What the strict limits cost. The pause and the lag of these skips are short
/// enough to be those of a delay that follows a skip hidden long before.
#[test]
fn a_skip_that_looks_like_a_hidden_one_costs_the_groups_before_it() {
    for rig in [
        skip_during_the_measured_backlog(7),
        skip_during_the_measured_backlog(8),
        jitter_next_to_a_skip(200.0, 41, -1_300_000),
        jitter_next_to_a_skip(700.0, 41, -370_000),
    ] {
        let (mut run, _, fault) = play(&rig);
        assert!(!fault.unwrap().keeps_confirmed);
        let segment = START..START + 13;
        assert_eq!(judge(segment.clone(), &run), SegmentProof::Open);
        // Without the comparison the skip could have come before them.
        assert_eq!(
            judge_after_the_stop(segment.clone(), &mut run, &rig),
            SegmentProof::Open
        );
        let rig = without_readings(rig);
        let (mut run, _, _) = play(&rig);
        assert_eq!(
            judge_after_the_stop(segment, &mut run, &rig),
            SegmentProof::Refuted
        );
    }
}

#[test]
fn a_shortfall_outside_the_stated_range_contradicts_the_monitor() {
    let first = START + 23;
    let camera = Camera::steady(START + 63).delayed(first, [5_970_000, 5_370_000, 4_770_000]);
    let cameras = vec![Camera::steady(START + 63), camera.skipping(&[first + 1])];
    let rig = without_readings(Rig::at(200.0, cameras));
    assert_eq!(fault(&rig).missing, [between(1, 1, 2)]);
    let all = START + 63;
    for (received, proof) in [
        ([all, all - 1], SegmentProof::Open),
        ([all, all - 2], SegmentProof::Open),
        ([all, all - 3], SegmentProof::Refuted),
        ([all, all + 1], SegmentProof::Refuted),
        // Camera 1 delivered every frame, so it was not the one that skipped.
        ([all - 1, all], SegmentProof::Refuted),
        ([all - 1, all - 1], SegmentProof::Refuted),
    ] {
        assert_eq!(
            judge_with_counts(START..first, &rig, &received),
            proof,
            "{received:?}"
        );
    }
}

#[test]
fn an_agreement_contradicts_a_fault_that_misses_a_frame() {
    // A repeated delivery after the fault can restore the number of frames.
    let skip = START + 3;
    let all = START + 13;
    let skipping = Camera::steady(all).skipping(&[skip]);
    let rig = Rig::at(200.0, vec![Camera::steady(all), skipping]);
    assert_eq!(fault(&rig).missing, [missing(1, 1)]);
    assert_eq!(
        judge_with_counts(START..skip, &rig, &[all, all]),
        SegmentProof::Refuted
    );
    // The same price is paid for a delay that is taken for a skip.
    let constant = Camera::steady(all).delayed(skip, [4_500_000; 3]);
    let rig = Rig::at(200.0, vec![Camera::steady(all), constant]);
    let (mut run, _, _) = play(&rig);
    assert_eq!(judge(START..skip, &run), SegmentProof::Proven);
    rig.stop(&mut run);
    assert!(run.has_contradiction());
    assert_eq!(judge(START..skip, &run), SegmentProof::Refuted);
}

#[test]
fn the_time_since_the_last_frame_limits_what_is_missing_after_a_lost_delivery() {
    // Camera 1 skips a pulse and the driver loses the frame of the next one, so
    // its number jumps by two and its interval is three periods.
    let skip = START + 3;
    let all = START + 13;
    let skipping = Camera::steady(all).skipping(&[skip, skip + 1]);
    let rig = without_readings(Rig::at(200.0, vec![Camera::steady(all), skipping]));
    let with_timestamp = (true, between(1, 1, 2), SegmentProof::Open);
    let without = (false, missing(1, 1), SegmentProof::Refuted);
    for (timestamp, expected, two_missing) in [with_timestamp, without] {
        let mut groups = rig.groups();
        let frame = groups[skip][1].as_mut().unwrap();
        frame.number += 1;
        frame.timestamp_ns = frame.timestamp_ns.filter(|_| timestamp);
        for (received, proof) in [
            (all, SegmentProof::Refuted),
            (all - 1, SegmentProof::Open),
            (all - 2, two_missing),
            (all - 3, SegmentProof::Refuted),
        ] {
            let mut run = rig.begin();
            for group in &groups[..skip] {
                run.observe(group).unwrap();
            }
            let fault = run.observe(&groups[skip]).unwrap_err();
            assert_eq!(fault.kind(), "delivery-id-discontinuity");
            assert_eq!(fault.missing, [expected]);
            rig.stop_with(&mut run, &[all, received]);
            assert_eq!(judge(START..skip, &run), proof, "{received}");
        }
    }
}

#[test]
fn groups_resolved_by_the_group_of_a_skip_are_confirmed() {
    // Camera 0 is on time again in the group that reveals the skip of camera 1.
    let skip = START + 23;
    let rig = Rig::at(
        200.0,
        vec![
            Camera::steady(START + 63).delayed(skip - 3, [4_500_000, 4 * MS, 3_500_000, 3 * MS]),
            Camera::steady(START + 63).skipping(&[skip]),
        ],
    );
    let (mut run, _, fault) = play(&rig);
    assert_eq!(fault.unwrap().first_group() as usize, skip);
    assert_eq!(confirmed(&run), START..skip);
    assert_eq!(
        judge_after_the_stop(START..skip, &mut run, &rig),
        SegmentProof::Proven
    );
}

#[test]
fn an_unusable_clock_keeps_the_losses_that_earlier_frames_have_proven() {
    // No delay is as long as the pause of camera 1, but only one frame shows it.
    let first = START + 3;
    for (skips, proven) in [(16, 0), (17, 1), (20, 4)] {
        let skipped: Vec<_> = (first..first + skips).collect();
        let all = first + skips + 2;
        let camera = Camera::steady(all).skipping(&skipped);
        let rig = Rig::at(200.0, vec![Camera::steady(all), camera]);
        for clock in unusable_clocks() {
            let mut groups = rig.groups();
            let before = groups[first][1].unwrap().timestamp_ns;
            groups[first + 1][1].as_mut().unwrap().timestamp_ns = clock(before);
            // The driver has lost a frame just then as well.
            for lost in [0, 1] {
                groups[first + 1][1].as_mut().unwrap().number += lost;
                let mut run = rig.begin();
                for group in &groups[..=first] {
                    run.observe(group).unwrap();
                }
                let fault = run.observe(&groups[first + 1]).unwrap_err();
                let expected = missing(1, proven + lost);
                let expected = [expected].into_iter().filter(|_| proven + lost > 0);
                assert_eq!(fault.missing, Vec::from_iter(expected), "{skips}");
            }
        }
    }
}

#[test]
fn a_long_pause_is_counted_with_the_exact_rate() {
    // The rounded period is 0.01 % too long, and the generator may be 0.02 % off.
    let skips = 5000;
    let skipped: Vec<_> = (START..START + skips).collect();
    let mut camera = Camera::steady(START + skips + 2);
    (camera.exposure_us, camera.readout_us) = (1.0, 1.0);
    let mut rig = Rig::at(250_030.0, vec![camera.clone(), camera.skipping(&skipped)]);
    for slow_ppm in [0.0, 200.0, -200.0] {
        rig.slow_ppm = slow_ppm;
        let fault = fault(&rig);
        let [loss] = fault.missing[..] else {
            panic!("{fault:?}")
        };
        let skips = skips as u64;
        let most = loss.at_most.unwrap();
        assert!(loss.at_least <= skips && skips <= most, "{loss:?}");
        assert!(loss.at_least >= skips - 20 && most <= skips + 3, "{loss:?}");
    }
}

#[test]
fn a_missing_timestamp_excuses_no_mismatch() {
    let rig = Rig::at(
        200.0,
        vec![
            Camera::steady(START + 60),
            Camera::steady(START + 60).skipping(&[START + 59]),
        ],
    );
    let rig = without_readings(rig);
    let mut run = rig.begin();
    let mut groups = rig.groups();
    groups[START + 40][0].as_mut().unwrap().timestamp_ns = None;
    for group in &groups {
        let _ = run.observe(group);
    }
    let segment = START..START + 20;
    assert_eq!(judge(segment.clone(), &run), SegmentProof::Open);
    assert_eq!(
        judge_after_the_stop(segment, &mut run, &rig),
        SegmentProof::Refuted
    );
}

#[test]
fn a_range_that_is_no_segment_is_an_error() {
    let (run, _) = settled(START + 5);
    let start = START as u64;
    let judged = |groups: Range<u64>| run.judge(groups);
    // Joined in the wrong order.
    let (first, last) = (run.segment(start..start + 1), run.segment(20..21));
    assert_eq!(last.through(&first).unwrap().numbers(), 20..start + 1);
    assert_eq!(judged(start..start + 5), Ok(SegmentProof::Proven));
    assert_eq!(judged(start + 2..start + 2), Err(InvalidSegment::Empty));
    assert_eq!(judged(0..start + 5), Err(InvalidSegment::Settling));
}

#[test]
fn a_skip_at_the_edge_of_the_bound_is_found() {
    // Every frame is as late as allowed, so the expected time is as well. The
    // frames after the skip are as early as allowed.
    let skip = START + 4;
    let spread = PairingMonitor::jitter_bound_ns(FrameRate::from_hz(200.0).unwrap());
    let late = Camera::steady(START + 30).delayed(0, vec![spread; START + 30]);
    let skipping = Camera::steady(START + 30)
        .delayed(0, vec![spread; skip])
        .skipping(&[skip]);
    let fault = fault(&Rig::at(200.0, vec![late, skipping]));
    assert_eq!(fault.cause, different(&[1]));
    assert_eq!(fault.first_group() as usize, skip);
}

#[test]
fn a_skip_of_every_camera_between_two_delays_is_found() {
    // No camera corrects the expected time for as long as possible: camera 1
    // skips the pulse between two delays, and camera 0 skips one while camera 1
    // is late. Later frames are as early as allowed.
    for hz in [200.0, 150.0, 100.0, 50.0] {
        let rate = FrameRate::from_hz(hz).unwrap();
        let delay = PairingMonitor::longest_delay(rate) as usize;
        let period = rate.period_ns();
        let early = 1 - PairingMonitor::jitter_bound_ns(rate);
        let step = period / 20;
        let end = 3 * delay + 10;
        let shrinking = |last| (0..delay as i64).rev().map(move |n| last + n * step);
        let mut rig = Rig::at(
            hz,
            vec![
                Camera::steady(end)
                    .delayed(2, shrinking(period / 2))
                    .skipping(&[delay + 2])
                    .delayed(delay + 3, vec![early; end]),
                Camera::steady(end)
                    .delayed(0, shrinking(period / 6))
                    .skipping(&[delay])
                    .delayed(delay + 1, shrinking(period / 2 - period / 12))
                    .delayed(2 * delay + 1, vec![early; end]),
            ],
        );
        rig.slow_ppm = -200.0;
        let (run, _, fault) = play(&rig);
        assert!(fault.is_some(), "{hz} Hz");
        assert!(!confirmed(&run).any(|group| rig.is_torn(group)), "{hz} Hz");
    }
}

#[test]
fn a_fast_generator_and_a_long_delay_do_not_look_like_a_wrong_time_base() {
    // All cameras use the bound in full. The expected time moves forward during
    // the delay while the pulses come earlier and earlier. The first frame
    // without any deviation arrives when that time is just still remembered.
    for hz in [200.0, 100.0, 50.0] {
        let rate = FrameRate::from_hz(hz).unwrap();
        let delay = PairingMonitor::longest_delay(rate) as usize;
        let settling = PairingMonitor::settling_groups(rate) as usize;
        let spread = PairingMonitor::jitter_bound_ns(rate) - 1;
        let first = settling + 2;
        let early = first + delay - 1 + settling;
        let step = rate.period_ns() / 16;
        let camera = Camera::steady(early + 3)
            .delayed(0, vec![spread; early])
            .delayed(first, (1..=delay as i64).rev().map(|n| spread + n * step));
        let mut rig = Rig::at(hz, vec![camera.clone(), camera]);
        rig.slow_ppm = -200.0;
        let (run, _, fault) = play(&rig);
        assert_eq!(fault, None, "{hz} Hz");
        assert_eq!(confirmed(&run), settling..early + 3, "{hz} Hz");
    }
}

#[test]
fn frames_before_a_clock_failure_keep_what_was_known_about_them() {
    let late = START + 3;
    let rig = Rig::at(
        200.0,
        vec![
            Camera::steady(START + 6),
            Camera::steady(START + 6).deviating(late, 3 * MS),
        ],
    );
    let mut run = rig.begin();
    let mut groups = rig.groups();
    for frame in groups[late + 1].iter_mut().flatten() {
        frame.timestamp_ns = None;
    }
    for group in &groups[..=late] {
        run.observe(group).unwrap();
    }
    let fault = run.observe(&groups[late + 1]).unwrap_err();
    assert_eq!(
        on_time(&fault),
        [(late, vec![true, false]), (late + 1, vec![false, false])]
    );
}
