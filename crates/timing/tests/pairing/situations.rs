//! Named situations. The bounds are covered by the property tests.

use std::{ops::Range, time::Duration};

use cam_recorder_events::{DeviceNanos, HostNanos};
use cam_recorder_timing::{
    AuditDecision, BoundaryReading, CameraDeliveries, CameraTiming, CaptureId, Contradiction,
    Delivery, FrameMismatch, FrameRate, GroupStatus, Inconclusive, InvalidSegment, OtherCapture,
    PairingFault, PairingFaultCause, PulseCountError, PulseRun, QuietBoundary, SegmentProof,
    Unsettled, UnsettledReason, WrongBoundary, capture_deadline,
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
    let groups = run.confirmed();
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
            PulseRun::longest_delay(rate),
            PulseRun::settling_groups(rate),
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
        assert_eq!(run.confirmed(), expected.1..expected.1, "{hz} Hz");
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

/// The timestamps cannot show this. The frame of pulse 2 of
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
    assert_eq!(judge(5..6, &run), SegmentProof::Refuted);
    // If both cameras stop delivering first, the counts at the stop do not show it.
    let mut run = begin();
    let _ = run.observe(&[None, None]);
    assert_eq!(confirmed(&run), 5..6);
    run.stop_counted(6, &[6, 6], false);
    assert!(!run.has_contradiction());
    assert_eq!(judge(5..6, &run), SegmentProof::Refuted);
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
    // Both could also have skipped a pulse after they were late together.
    assert_eq!(fault.unwrap().cause, PairingFaultCause::UnexplainedInterval);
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
    assert_eq!(fault.cause, PairingFaultCause::UnexplainedInterval);
    assert_eq!(fault.first_group(), 0);
}

#[test]
fn a_wrong_time_base_blames_no_camera_and_proves_nothing() {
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
        assert!(
            on_time(&fault)
                .iter()
                .all(|(_, frames)| *frames == [false, false])
        );
        // The timestamps had confirmed wrong groups. The comparison has not.
        let segment = START..START + 2;
        assert!(rig.is_torn(START) && confirmed(&run).contains(&(START + 1)));
        assert_eq!(judge(segment.clone(), &run), SegmentProof::Refuted);
        assert_eq!(
            judge_after_the_stop(segment, &mut run, &rig),
            SegmentProof::Refuted
        );
    }
}

#[test]
fn a_wrong_time_base_confirms_no_group_that_was_still_waiting() {
    let end = START + 5;
    let camera = Camera::steady(end + 9).delayed(0, vec![4_700_000; end]);
    // Camera 1 is on time again when camera 0 shows that the time was wrong.
    let waiting = camera.clone().delayed(end - 1, [7_500_000, 3 * MS]);
    let (run, _, fault) = play(&Rig::at(200.0, vec![camera, waiting]));
    assert_eq!(fault.unwrap().cause, PairingFaultCause::WrongTimeBase);
    assert_eq!(confirmed(&run), START..end - 1);
}

/// Nothing is skipped, but both cameras are late for longer than tolerated.
fn late_for_too_long() -> Rig {
    let camera = Camera::steady(60).delayed(0, vec![4_700_000; START + 5]);
    Rig::at(200.0, vec![camera; 2])
}

/// Their first frames on time are a fault, because the time expected before was wrong. The same
/// frames show that nothing was skipped before them.
#[test]
fn the_group_with_a_fault_can_prove_the_groups_before_it() {
    let rig = late_for_too_long();
    let (mut run, _, fault) = play(&rig);
    let first = fault.unwrap().first_group() as usize;
    assert_eq!(judge(START..first, &run), SegmentProof::Proven);
    assert_eq!(judge(START..first + 1, &run), SegmentProof::Refuted);
    rig.stop(&mut run);
    assert_eq!(judge(START..first, &run), SegmentProof::Proven);
}

#[test]
fn a_fault_refutes_what_was_not_compared_whatever_is_counted_later() {
    for rig in [late_for_too_long(), losing_triggers(60, &[30, 50])] {
        let rig = without_readings(rig);
        let (mut run, _, fault) = play(&rig);
        assert!(fault.is_some());
        let segment = START..START + 4;
        assert!(confirmed(&run).contains(&segment.end));
        assert_eq!(judge(segment.clone(), &run), SegmentProof::Refuted);
        assert_eq!(
            judge_after_the_stop(segment, &mut run, &rig),
            SegmentProof::Refuted
        );
        assert!(!run.has_contradiction());
    }
}

#[test]
fn a_skip_that_shows_up_too_late_refutes_the_groups_before_it() {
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
    // The timestamps had confirmed groups that are wrong.
    assert!(rig.is_torn(START) && confirmed(&run).contains(&START));
    assert_eq!(judge(START..START + 1, &run), SegmentProof::Refuted);
    assert_eq!(
        judge_after_the_stop(START..START + 1, &mut run, &rig),
        SegmentProof::Refuted
    );
}

#[test]
fn a_lag_that_jumps_without_a_pause_of_the_camera_refutes_the_groups_before_it() {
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
    assert!(rig.is_torn(START) && confirmed(&run).contains(&START));
    assert_eq!(judge(START..START + 1, &run), SegmentProof::Refuted);
    assert_eq!(
        judge_after_the_stop(START..START + 1, &mut run, &rig),
        SegmentProof::Refuted
    );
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
    right.timestamp_ns = Some(DeviceNanos(12_345));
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
fn the_reason_of_a_fault_names_the_cameras() {
    let names = ["left", "right"];
    let steady = || Camera::steady(START + 12);
    let skipping = || steady().skipping(&[START + 5]);
    let reason = |cameras| fault(&Rig::at(200.0, cameras)).reason(&names);
    assert_eq!(
        reason(vec![steady(), skipping()]),
        "imaWorx cannot verify Frame Trigger correspondence: \
         frame times exceeded the tolerance for right"
    );
    assert_eq!(
        reason(vec![skipping(), skipping()]),
        "imaWorx deliveries contain an unexplained Frame Trigger interval. \
         Late transfers for left, right do not show which cameras, if any, skipped a pulse"
    );
    // Both are late from the start on, and the right one is the first on time.
    let late = |groups| steady().delayed(0, vec![4_700_000; groups]);
    assert_eq!(
        reason(vec![late(START + 6), late(START + 5)]),
        "imaWorx cannot verify Frame Trigger correspondence: \
         a frame arrived before its Frame Trigger for right"
    );
    let (mut run, [left, mut right]) = settled(START);
    right.number += 1;
    let fault = run.observe(&[Some(left), Some(right)]).unwrap_err();
    assert_eq!(
        fault.reason(&names),
        "delivery identifier is not consecutive for right"
    );
}

#[test]
fn a_missing_timestamp_is_never_accepted() {
    for (at, timestamp_ns) in [
        (0, None),
        (0, Some(DeviceNanos(0))),
        (START + 4, None),
        (START + 4, Some(DeviceNanos(0))),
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

/// Both cameras are 3 ms late from the start on. When camera 0 skips a pulse, its next frame has
/// no delay any more, so it comes only 2 ms later than expected.
#[test]
fn a_frame_of_a_later_pulse_is_not_called_on_time() {
    let skip = START + 3;
    let rig = Rig::at(
        200.0,
        vec![
            Camera::steady(30)
                .delayed(0, vec![3 * MS; skip])
                .skipping(&[skip]),
            Camera::steady(30).delayed(0, vec![3 * MS; 30]),
        ],
    );
    let mut groups = rig.groups();
    groups[skip][1].as_mut().unwrap().timestamp_ns = None;
    let mut run = rig.begin();
    for group in &groups[..skip] {
        run.observe(group).unwrap();
    }
    assert_eq!(run.compared_groups() as usize, skip);
    let fault = run.observe(&groups[skip]).unwrap_err();
    assert!(rig.is_torn(skip));
    assert_eq!(on_time(&fault), [(skip, vec![false, false])]);
}

#[test]
fn nothing_is_called_on_time_before_the_time_is_known() {
    // Camera 0 skips the first pulse. Camera 1 is almost as late in its first
    // frame, and its second one says nothing.
    let mut run = Rig::at(100.0, vec![Camera::steady(2); 2]).begin();
    let frame = |number, ms: u64| {
        Some(Delivery {
            number,
            timestamp_ns: Some(DeviceNanos(1_000_000_000 + ms * 1_000_000)),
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

/// Reporting a fault must not end the recorder.
#[test]
fn a_missing_name_does_not_keep_the_operator_from_a_fault() {
    let cameras = vec![Camera::steady(30), Camera::steady(30).skipping(&[20])];
    let mut fault = fault(&Rig::at(200.0, cameras));
    let second = || vec![1];
    for (cause, position) in [
        (different(&[1]), "#2"),
        (PairingFaultCause::UnexplainedInterval, "#2"),
        // The first camera came earliest.
        (PairingFaultCause::WrongTimeBase, "#1"),
        (
            PairingFaultCause::MissingTimestamp { cameras: second() },
            "#2",
        ),
        (PairingFaultCause::ClockWentBack { cameras: second() }, "#2"),
        (
            PairingFaultCause::DeliveryNumber { cameras: second() },
            "#2",
        ),
        (PairingFaultCause::MissingCamera { cameras: second() }, "#2"),
    ] {
        fault.cause = cause;
        let reason = fault.reason::<&str>(&[]);
        assert!(reason.contains(position), "{reason}");
    }
    // Nor do missing groups, which the late cameras are taken from.
    fault.cause = PairingFaultCause::UnexplainedInterval;
    fault.groups.clear();
    assert!(!fault.reason::<&str>(&[]).is_empty());
}

#[test]
fn a_final_reading_of_other_cameras_is_refused_also_if_it_did_not_settle() {
    let (mut run, _) = settled(START + 5);
    let capture = run.segment(0..1).capture();
    let reading = |queued: &[u64]| {
        let cameras = queued.iter().map(|&queued| CameraDeliveries {
            received: 22,
            queued,
        });
        BoundaryReading {
            capture,
            pulse_count: 0,
            cameras: cameras.collect(),
        }
    };
    for (earlier, later) in [(&[0, 0, 1][..], &[0, 0][..]), (&[0, 0], &[0, 0, 1])] {
        let error = QuietBoundary::settled(&reading(earlier), reading(later)).unwrap_err();
        let refused = WrongBoundary::OtherCameras {
            counted_cameras: 3,
            cameras: 2,
        };
        assert_eq!(run.give_up(error), Err(refused));
        assert_eq!(run.audit(), None);
    }
    let mut give_up = |queued: &[u64]| {
        let reading = reading(queued);
        run.give_up(QuietBoundary::settled(&reading, reading.clone()).unwrap_err())
    };
    for queued in [&[0, 0, 1][..], &[1, 0, 0], &[1]] {
        let refused = WrongBoundary::OtherCameras {
            counted_cameras: queued.len(),
            cameras: 2,
        };
        assert_eq!(give_up(queued), Err(refused));
    }
    assert_eq!(give_up(&[0, 1]), Ok(()));
    let summary = run.audit().unwrap().summary(&["left", "right"]);
    assert!(summary.ends_with("frames of camera right are still queued"));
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
    let more = Contradiction::MoreFramesThanCounted {
        camera: 0,
        frames: 40,
        counted: 30,
    };
    assert_eq!(run.audit(), Some(&AuditDecision::Contradicted(more)));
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
    let more = Contradiction::MoreFramesThanCounted {
        camera: 1,
        frames: 31,
        counted: 30,
    };
    assert_eq!(run.contradictions(), std::slice::from_ref(&more));
    assert_eq!(run.audit(), Some(&AuditDecision::Contradicted(more)));
    assert_eq!(judge(START..30, &run), SegmentProof::Refuted);
}

#[test]
fn a_contradiction_that_refutes_everything_is_reported_after_missing_frames() {
    let rig = Rig::at(200.0, vec![Camera::steady(31); 2]);
    let groups = rig.groups();
    let mut run = rig.begin();
    for group in &groups[..30] {
        run.observe(group).unwrap();
    }
    run.stop_counted(31, &[31, 30], false);
    let missing = Contradiction::FramesMissing {
        pulses: 31,
        cameras: vec![FrameMismatch {
            camera: 1,
            received: 30,
        }],
    };
    assert_eq!(run.contradictions(), std::slice::from_ref(&missing));
    assert_eq!(judge(START..30, &run), SegmentProof::Proven);
    let _ = run.observe(&[None, groups[30][1]]);
    let more = Contradiction::MoreFramesThanCounted {
        camera: 1,
        frames: 31,
        counted: 30,
    };
    assert_eq!(run.contradictions(), [missing, more]);
    assert_eq!(judge(START..30, &run), SegmentProof::Refuted);
}

#[test]
fn a_group_without_a_pulse_of_its_own_is_a_contradiction() {
    let rig = without_readings(Rig::at(200.0, vec![Camera::steady(30); 2]));
    let after = Reading::at(29 * 5 * MS + 10 * MS);
    for (pulses, expected) in [
        (30, vec![]),
        (
            29,
            vec![Contradiction::FewerPulsesThanGroups {
                group: 29,
                pulses: 29,
            }],
        ),
    ] {
        let (mut run, _, _) = play(&rig);
        run.read(&after, pulses);
        assert_eq!(run.contradictions(), expected);
    }
}

/// Exposure and readout are over sooner than the counter may show the pulse. So there are
/// readings that find fewer pulses than groups received before.
#[test]
fn a_frame_that_comes_before_the_counter_shows_its_pulse_is_no_contradiction() {
    let mut camera = Camera::steady(40);
    (camera.exposure_us, camera.readout_us) = (50.0, 50.0);
    let mut rig = Rig::at(200.0, vec![camera; 2]);
    rig.early_ns = vec![150_000];
    let (run, _, fault) = play(&rig);
    assert_eq!((fault, run.contradiction()), (None, None));
    assert_eq!(judge(START..40, &run), SegmentProof::Proven);
}

#[test]
fn frames_that_were_lost_or_not_observed_do_not_refute_the_run() {
    let segment = START..START + 10;
    let all = START + 20;
    let rig = Rig::at(200.0, vec![Camera::steady(all); 2]);
    // The program took the last frames from the driver but stopped before it had
    // observed them.
    for (rig, proof) in [
        (rig.clone(), SegmentProof::Proven),
        // It could be any groups that are missing.
        (without_readings(rig.clone()), SegmentProof::Open),
    ] {
        let mut run = rig.begin();
        for group in &rig.groups()[..all - 5] {
            run.observe(group).unwrap();
        }
        rig.stop(&mut run);
        assert!(!run.has_contradiction());
        assert_eq!(judge(segment.clone(), &run), proof);
    }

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

/// Each frame comes 1.5 us earlier than the one before, compared with the applied rate.
#[test]
fn a_generator_faster_than_its_rate_is_reported_with_a_camera_and_a_group() {
    let mut rig = Rig::at(200.0, vec![Camera::steady(1000); 2]);
    rig.slow_ppm = -300.0;
    let mut run = rig.begin();
    let mut groups = rig.groups().into_iter();
    while !run.has_contradiction() {
        run.observe(&groups.next().unwrap()).unwrap();
    }
    let group = run.received_groups() - 1;
    let [
        Contradiction::FrameBeforePulse {
            camera: 0,
            group: named,
            early_ns,
        },
    ] = *run.contradictions()
    else {
        panic!("{:?}", run.contradictions());
    };
    assert_eq!(named, group);
    // It is reported as soon as the 0.2 ms are used up.
    assert!((1..2000).contains(&early_ns), "{early_ns}");
    assert_eq!(judge(START..START + 1, &run), SegmentProof::Refuted);
    for group in groups {
        run.observe(&group).unwrap();
    }
    rig.stop(&mut run);
    assert_eq!(run.contradictions().len(), 1);
    // The counts agree with each other.
    let audit = run.audit().unwrap().summary(&["left", "right"]);
    let early_us = early_ns as f64 / 1e3;
    assert_eq!(
        audit,
        format!(
            "imaWorx pulses and frames contradict each other: the frame of camera left in \
             group {group} ended {early_us:.1} us before its Frame Trigger can have caused it. \
             Either the generator is faster than its setting, or a setting of the camera \
             differs from the one read back, or the counter misses pulses"
        )
    );
}

/// The counter shows pulse 19 later than pulse 18, so a reading directly before that says less
/// about pulse 18. The frames end as soon as they may. Up to 10 us are allowed for, and what
/// the tolerances of both clocks leave in this case.
#[test]
fn pulses_that_the_counter_shows_with_different_delays_prove_and_refute_nothing_wrong() {
    // Camera 1 of a torn group hides that camera 0 has skipped pulse 0.
    let judged = |later_ns: i64, is_torn: bool| {
        let mut camera = Camera::steady(20);
        (camera.exposure_us, camera.readout_us) = (1000.0, 4200.0);
        let (cameras, groups) = if is_torn {
            let late = camera.clone().delayed(0, vec![5 * MS; 20]);
            (vec![camera.skipping(&[0]), late], 18)
        } else {
            (vec![camera; 2], 19)
        };
        let mut rig = without_readings(Rig::at(200.0, cameras));
        rig.counter_ns = vec![0; 20];
        rig.counter_ns[19] = later_ns;
        rig.early_ns = vec![199_999];
        let mut run = rig.begin();
        for group in &rig.groups()[..groups] {
            run.observe(group).unwrap();
        }
        run.read(&Reading::at(95 * MS + later_ns - 100), 19);
        run.read(&Reading::at(95 * MS + 200_000), 20);
        assert_eq!(rig.is_torn(groups - 1), is_torn);
        (judge(groups - 1..groups, &run), run.contradictions().len())
    };
    for later_ns in [100, 5_000, 10_000] {
        assert_eq!(judged(later_ns, false), (SegmentProof::Proven, 0));
        assert_eq!(judged(later_ns, true), (SegmentProof::Open, 0));
    }
    assert_eq!(judged(13_000, false), (SegmentProof::Refuted, 1));
    assert_eq!(judged(13_000, true), (SegmentProof::Proven, 0));
}

/// The counter shows pulse 10 as much later than pulse 9 as is allowed. A clock that runs fast
/// makes the time between them look even longer, but the generator has not paused.
#[test]
fn a_pulse_that_the_counter_shows_late_is_no_pause_of_the_generator() {
    let mut rig = Rig::at(200.0, vec![Camera::steady(30); 2]);
    rig.counter_ns = vec![0; 30];
    rig.counter_ns[10] = 10_000;
    rig.host.fast_ppm = vec![142_000];
    // The first two both find ten pulses.
    let around = [9 * 5 * MS, 10 * 5 * MS + 9_999];
    let later = rig.pulses_ns().skip(11).map(|ns| ns - 1000);
    let readings = around.into_iter().chain(later);
    rig.host.readings = Some(readings.map(Reading::at).collect());
    let (run, _, _) = play(&rig);
    assert_eq!(run.compared_groups(), 30);
}

/// The counter shows the first pulse about 0.1 ms later than all others. With a short exposure
/// and readout its frames can come before that.
#[test]
fn a_first_pulse_that_the_counter_shows_late_proves_and_refutes_nothing_wrong() {
    let mut camera = Camera::steady(20);
    (camera.exposure_us, camera.readout_us) = (75.0, 75.0);
    // Camera 1 hides that camera 0 has skipped pulse 1.
    let late = camera.clone().delayed(1, vec![5 * MS; 19]);
    let mut rig = without_readings(Rig::at(200.0, vec![camera.skipping(&[1]), late]));
    rig.counter_ns = vec![116_000];
    rig.early_ns = vec![110_000];
    let mut run = rig.begin();
    let groups = rig.groups();
    run.observe(&groups[0]).unwrap();
    run.read(&Reading::at(114_000), 0);
    run.read(&Reading::at(200_000), 1);
    let _ = run.observe(&groups[1]);
    assert_eq!(run.contradictions(), []);
    assert!(rig.is_torn(1));
    assert_eq!(run.compared_groups(), 0);
}

/// The comparison relies on a counter that counts the start of a pulse. A reading directly
/// after a start already shows the pulse, however wide it is, and so says nothing about it.
#[test]
fn a_reading_right_after_the_start_of_a_pulse_already_counts_it() {
    // Camera 0 is always one period late, which hides that camera 1 skipped pulse 0.
    let late = Camera::steady(40).delayed(0, vec![5 * MS; 40]);
    let mut rig = Rig::at(200.0, vec![late, Camera::steady(40).skipping(&[0])]);
    let readings = (0..40).map(|pulse| Reading::at(pulse * 5 * MS + 1000));
    rig.host.readings = Some(readings.collect());
    let (run, _, fault) = play(&rig);
    assert_eq!((fault, run.contradiction()), (None, None));
    assert!(rig.is_torn(20) && confirmed(&run).contains(&20));
    assert_eq!(judge(20..21, &run), SegmentProof::Open);
}

#[test]
fn a_reading_after_a_fault_proves_nothing_more() {
    let mut camera = Camera::steady(START + 9);
    (camera.exposure_us, camera.readout_us) = (1000.0, 500.0);
    let rig = without_readings(Rig::at(200.0, vec![camera; 2]));
    let mut groups = rig.groups();
    groups[20][1].as_mut().unwrap().number += 1;
    let mut run = rig.begin();
    let before = |pulse: usize| Reading::at(pulse as i64 * 5 * MS - 1000);
    for group in &groups[..20] {
        run.observe(group).unwrap();
    }
    run.read(&before(20), 20);
    let _ = run.observe(&groups[20]).unwrap_err();
    let proof = judge(START..20, &run);
    let compared = run.compared_groups();
    run.read(&before(21), 21);
    assert_eq!(judge(START..20, &run), proof);
    assert_eq!(run.compared_groups(), compared);
}

#[test]
fn a_reading_has_to_be_passed_on_before_a_later_group_with_a_fault() {
    let rig = without_readings(Rig::at(200.0, vec![Camera::steady(START + 9); 2]));
    let mut groups = rig.groups();
    groups[21][1].as_mut().unwrap().number += 1;
    let before = |pulse: usize| Reading::at(pulse as i64 * 5 * MS - 1000);
    for (is_late, proof) in [(false, SegmentProof::Proven), (true, SegmentProof::Refuted)] {
        let mut run = rig.begin();
        for group in &groups[..21] {
            run.observe(group).unwrap();
        }
        run.read(&before(22), 22);
        if !is_late {
            run.read(&before(23), 23);
        }
        let _ = run.observe(&groups[21]).unwrap_err();
        if is_late {
            run.read(&before(23), 23);
        }
        assert_eq!(judge(START..21, &run), proof);
    }
}

#[test]
fn a_reading_after_a_fault_still_shows_a_wrong_counter() {
    let mut rig = Rig::at(200.0, vec![Camera::steady(31); 2]);
    let readings = (1..=20).map(|pulse| Reading::at(pulse * 5 * MS - 1000));
    rig.host.readings = Some(readings.collect());
    let mut groups = rig.groups();
    groups[30][1].as_mut().unwrap().number += 1;
    let mut run = rig.begin();
    for group in &groups[..30] {
        run.observe(group).unwrap();
    }
    assert_eq!(judge(START..30, &run), SegmentProof::Proven);
    let _ = run.observe(&groups[30]).unwrap_err();
    assert_eq!(judge(START..30, &run), SegmentProof::Proven);
    run.read(&Reading::at(31 * 5 * MS), 29);
    assert_eq!(
        run.contradictions(),
        [Contradiction::FewerPulsesThanGroups {
            group: 30,
            pulses: 29,
        }]
    );
    assert_eq!(judge(START..30, &run), SegmentProof::Refuted);
}

#[test]
fn the_group_with_a_fault_and_later_ones_still_show_a_contradiction() {
    let mut rig = Rig::at(200.0, vec![Camera::steady(33); 2]);
    let readings = (1..=20).map(|pulse| Reading::at(pulse * 5 * MS - 1000));
    rig.host.readings = Some(readings.collect());
    let mut groups = rig.groups();
    // Camera 1 says nothing about its pulses from here on.
    groups[30][1] = None;
    for last in 30..33 {
        let mut run = rig.begin();
        for group in &groups[..=last] {
            let _ = run.observe(group);
        }
        assert_eq!(run.fault().unwrap().first_group(), 30);
        assert_eq!(judge(START..30, &run), SegmentProof::Proven);
        // Camera 0 alone needed one pulse more.
        run.read(&Reading::at((last as i64 + 2) * 5 * MS), last);
        let group = last as u64;
        let fewer = Contradiction::FewerPulsesThanGroups {
            group,
            pulses: group,
        };
        assert_eq!(run.contradictions(), [fewer]);
        assert_eq!(judge(START..30, &run), SegmentProof::Refuted);
    }

    // The frame of camera 0 in the group with the fault comes before its pulse.
    let mut groups = rig.groups();
    groups[30][1].as_mut().unwrap().timestamp_ns = None;
    let ns = groups[30][0]
        .as_mut()
        .unwrap()
        .timestamp_ns
        .as_mut()
        .unwrap();
    ns.0 -= 500_000;
    let mut run = rig.begin();
    for group in &groups[..30] {
        run.observe(group).unwrap();
    }
    let fault = run.observe(&groups[30]).unwrap_err();
    let missing = PairingFaultCause::MissingTimestamp { cameras: vec![1] };
    assert_eq!(fault.cause, missing);
    let _ = run.observe(&groups[31]);
    // It is returned once, together with the fault, and kept.
    let [early] = run.contradictions() else {
        panic!("{:?}", run.contradictions());
    };
    assert!(matches!(
        early,
        Contradiction::FrameBeforePulse {
            camera: 0,
            group: 30,
            ..
        }
    ));
    assert_eq!(run.contradiction(), Some(early));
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
    // The next pulse never came, and the counter then shows one that does not exist.
    let due = all as i64 * 5 * MS;
    run.read(&Reading::at(due + 2 * MS), all);
    run.read(&Reading::at(due + 3 * MS), all + 1);
    assert!(!confirmed(&run).is_empty());
    assert_eq!(judge(confirmed(&run), &run), SegmentProof::Open);
}

/// The generator has stopped by itself. The counter then shows two pulses more, for which there
/// was not enough time.
#[test]
fn a_count_that_rose_too_fast_confirms_no_reading_before_it() {
    let all = START + 20;
    let mut camera = Camera::steady(all);
    (camera.exposure_us, camera.readout_us) = (1000.0, 500.0);
    let late = camera.clone().delayed(0, vec![5 * MS; all]);
    let rig = without_readings(Rig::at(200.0, vec![late, camera.skipping(&[0])]));
    let (mut run, _, _) = play(&rig);
    let due = all as i64 * 5 * MS;
    run.read(&Reading::at(due + 2 * MS), all);
    assert_eq!(
        run.try_to_read(&Reading::at(due + 3 * MS), all + 2),
        Err(PulseCountError::TooManyPulses {
            pulses: 2,
            possible: 1,
        })
    );
    assert!(!confirmed(&run).is_empty());
    assert_eq!(judge(confirmed(&run), &run), SegmentProof::Open);
}

/// The same after so many pulses that a rounded period would allow one too many.
#[test]
fn a_long_rise_is_limited_by_the_exact_rate() {
    let all = START + 20;
    let mut camera = Camera::steady(all);
    (camera.exposure_us, camera.readout_us) = (1000.0, 500.0);
    let late = camera.clone().delayed(0, vec![5 * MS; all]);
    let rig = without_readings(Rig::at(200.0, vec![late, camera.skipping(&[0])]));
    let (mut run, _, _) = play(&rig);
    let first = all as i64 * 5 * MS + 2 * MS;
    run.read(&Reading::at(first), all);
    assert_eq!(
        run.try_to_read(&Reading::at(first + 44_435_542_000), all + 10_001),
        Err(PulseCountError::TooManyPulses {
            pulses: 10_001,
            possible: 10_000,
        })
    );
    assert_eq!(judge(confirmed(&run), &run), SegmentProof::Open);
}

/// The generator has stopped by itself after 37 pulses. The count rises once more, but so late
/// that the pulse after that one must have come too.
#[test]
fn a_slow_rise_can_already_establish_a_stop() {
    let mut camera = Camera::steady(37);
    (camera.exposure_us, camera.readout_us) = (1000.0, 500.0);
    let late = camera.clone().delayed(0, vec![5 * MS; 37]);
    let mut rig = Rig::at(200.0, vec![late, camera.skipping(&[0])]);
    rig.host.readings = Some(vec![Reading::at(175_100_000)]);
    let (mut run, _, _) = play(&rig);
    run.read(&Reading::at(187 * MS), 37);
    run.read(&Reading::at(188 * MS), 38);
    assert!(rig.is_torn(35));
    assert_eq!(judge(35..36, &run), SegmentProof::Open);
}

/// One pulse in 11 ms is possible at 200 Hz, because two can be just outside of the readings.
/// Two pulses in 22 ms are not.
#[test]
fn slow_rises_add_up_to_a_stop() {
    let mut camera = Camera::steady(37);
    (camera.exposure_us, camera.readout_us) = (1000.0, 500.0);
    let late = camera.clone().delayed(0, vec![5 * MS; 37]);
    let mut rig = Rig::at(200.0, vec![late, camera.skipping(&[0])]);
    rig.host.readings = Some(Vec::new());
    let (mut run, _, _) = play(&rig);
    for (ms, pulses) in [(181, 37), (192, 38), (203, 39)] {
        run.read(&Reading::at(ms * MS), pulses);
    }
    assert!(rig.is_torn(35));
    assert_eq!(judge(35..36, &run), SegmentProof::Open);
}

/// One pulse in 3 ms is possible at 200 Hz, because it can come just after a reading. Four
/// pulses in 12 ms are not.
#[test]
fn fast_rises_add_up_to_an_error() {
    let mut run = without_readings(Rig::at(200.0, vec![Camera::steady(30)])).begin();
    for (ms, pulses) in [(20, 5), (23, 6), (26, 7), (29, 8)] {
        run.read(&Reading::at(ms * MS), pulses);
    }
    assert_eq!(
        run.try_to_read(&Reading::at(32 * MS), 9),
        Err(PulseCountError::TooManyPulses {
            pulses: 1,
            possible: 0,
        })
    );
}

/// Every reading comes one pulse and the longest tolerated time after the one before, or less
/// than 1 ns later. So the first one is the strictest, and only it shows the stop.
#[test]
fn rounding_does_not_hide_a_stop() {
    let mut camera = Camera::steady(37);
    (camera.exposure_us, camera.readout_us) = (1000.0, 500.0);
    let late = camera.clone().delayed(0, vec![5 * MS; 37]);
    let mut rig = Rig::at(200.0, vec![late, camera.skipping(&[0])]);
    let readings = (0..6).map(|i| Reading::at(150_100_000 + i * 5_715_432));
    rig.host.readings = Some(readings.collect());
    let (mut run, _, _) = play(&rig);
    run.read(&Reading::at(190_119_446), 37);
    run.read(&Reading::at(195_834_874), 38);
    assert!(rig.is_torn(35));
    assert_eq!(judge(35..36, &run), SegmentProof::Open);
}

/// The same for the shortest tolerated time.
#[test]
fn rounding_does_not_weaken_the_upper_limit() {
    let mut run = without_readings(Rig::at(200.0, vec![Camera::steady(40)])).begin();
    for i in 0..8 {
        run.read(&Reading::at(154_900_000 + i * 4_443_554), 31 + i as usize);
    }
    assert_eq!(
        run.try_to_read(&Reading::at(190_439_545), 40),
        Err(PulseCountError::TooManyPulses {
            pulses: 2,
            possible: 1,
        })
    );
}

/// The reading just before 105 ms counts only when the one at 114 ms confirms it. By then
/// group 21 has come. In the last case even group 20 precedes the sharp reading in the queue.
#[test]
fn a_reading_is_compared_with_all_groups_since_the_one_before_it() {
    let weak = Reading::at(96 * MS);
    let sharp = Reading::at(104_999_000);
    let late = Reading {
        passed: 110 * MS,
        ..sharp
    };
    let confirming = Reading::at(114 * MS);
    for (early, readings, groups_before_sharp) in [
        (20, vec![sharp, confirming], 20),
        (19, vec![weak, sharp, confirming], 20),
        (19, vec![weak, late, confirming], 21),
    ] {
        let mut rig = Rig::at(200.0, vec![Camera::steady(24); 2]);
        rig.early_ns = vec![0; 24];
        rig.early_ns[early] = 1_000_000;
        rig.host.readings = Some(readings);
        let (run, _, _) = play(&rig);
        let reading = run.taken().iter().find(|r| r.pulses == 21).unwrap();
        assert_eq!(reading.groups, groups_before_sharp);
        assert!(
            matches!(run.contradiction(), Some(Contradiction::FrameBeforePulse { group, .. })
                if *group == early as u64),
            "{early}"
        );
        assert_eq!(judge(early..early + 1, &run), SegmentProof::Refuted);
    }
}

/// At 200 Hz some readings repeat a count. At 700 Hz pulses come faster than readings.
#[test]
fn time_until_the_reading_queue_fills_without_groups() {
    for (hz, expected_ms) in [(200, 5120), (700, 2367)] {
        let rig = without_readings(Rig::at(hz as f64, vec![Camera::steady(6 * hz)]));
        let shown = rig.shown_ns();
        let interval = PulseRun::reading_interval(rig.rate()).as_nanos() as usize;
        let mut run = rig.begin();
        let mut readings = (0..=*shown.last().unwrap()).step_by(interval);
        let (elapsed, error) = readings
            .find_map(|ns| {
                let count = shown.partition_point(|&at| at <= ns);
                run.try_to_read(&Reading::at(ns), count)
                    .err()
                    .map(|error| (ns, error))
            })
            .expect("the counter should be lost within six seconds");
        assert_eq!(
            error,
            PulseCountError::GroupsTooFarBehind { readings: 1024 }
        );
        assert_eq!((elapsed + MS / 2) / MS, expected_ms);
        assert!(run.is_counter_lost());
    }
}

/// The readings go on without the groups. The last one has no room any more, and it is the one
/// that the last group would contradict.
#[test]
fn groups_that_are_too_far_behind_end_all_proofs() {
    let rig = without_readings(Rig::at(200.0, vec![Camera::steady(1100); 2]));
    let groups = rig.groups();
    let mut run = rig.begin();
    let read = |run: &mut Run, pulse: i64| {
        run.try_to_read(&Reading::at(pulse * 5 * MS - 1000), pulse as usize)
    };
    for (pulse, group) in (1..=30).zip(&groups) {
        read(&mut run, pulse).unwrap();
        run.observe(group).unwrap();
    }
    read(&mut run, 31).unwrap();
    assert_eq!(judge(START..29, &run), SegmentProof::Proven);
    // The one with 29 pulses still waits, in case the next group needs a pulse that it missed.
    let waiting = 32..29 + 1024;
    for pulse in waiting.clone() {
        read(&mut run, pulse).unwrap();
    }
    // The same count again needs no room.
    read(&mut run, waiting.end - 1).unwrap();
    assert!(!run.is_counter_lost());
    let full = Err(PulseCountError::GroupsTooFarBehind { readings: 1024 });
    assert_eq!(read(&mut run, waiting.end), full);
    assert!(run.is_counter_lost());
    for group in &groups[30..] {
        run.observe(group).unwrap();
    }
    assert_eq!(read(&mut run, waiting.end + 1), full);
    rig.stop(&mut run);
    assert_eq!(run.contradiction(), None);
    assert_eq!(judge(START..29, &run), SegmentProof::Proven);
    assert_eq!(judge(31..32, &run), SegmentProof::Open);
}

/// Group 30 can contradict the count immediately. For group 31 the next
/// reading must first confirm that the generator kept running. That comparison
/// needs all groups since the reading and is lost when the queue overflows.
#[test]
fn a_reading_with_too_many_groups_after_it_proves_nothing() {
    for (early, groups_after) in [(30, 1024), (30, 1025), (31, 1024), (31, 1025)] {
        let mut rig = Rig::at(200.0, vec![Camera::steady(1100); 2]);
        rig.early_ns = vec![0; 1100];
        rig.early_ns[early] = 1_000_000;
        rig = without_readings(rig);
        let groups = rig.groups();
        let last = 30 + groups_after;
        let mut run = rig.begin();
        for group in &groups[..30] {
            run.observe(group).unwrap();
        }
        run.read(&Reading::at(30 * 5 * MS - 1000), 30);
        for group in &groups[30..last] {
            run.observe(group).unwrap();
        }
        let read = |run: &mut Run, pulse: usize| {
            run.read(&Reading::at(pulse as i64 * 5 * MS - 1000), pulse);
        };
        assert_eq!(run.has_contradiction(), early == 30);
        read(&mut run, last);
        assert_eq!(run.has_contradiction(), early == 30 || groups_after == 1024);
        if early == 31 && groups_after > 1024 {
            assert_eq!(run.compared_groups(), 0);
            run.observe(&groups[last]).unwrap();
            read(&mut run, last + 1);
            assert_eq!(run.compared_groups(), last as u64 + 1);
        }
    }
}

/// Groups without any time say nothing, but the readings before them are done.
#[test]
fn groups_without_timestamps_do_not_count_as_missing() {
    let rig = without_readings(Rig::at(200.0, vec![Camera::steady(1100); 2]));
    let mut run = rig.begin();
    for (pulse, mut group) in (1..).zip(rig.groups()) {
        run.read(&Reading::at(pulse * 5 * MS - 1000), pulse as usize);
        for frame in group.iter_mut().flatten() {
            frame.timestamp_ns = None;
        }
        let _ = run.observe(&group);
    }
    assert!(!run.is_counter_lost());
}

/// The gap is too long whatever is read after it. Until then group 20 waits for the timestamps
/// of the next one.
#[test]
fn a_gap_that_is_too_long_ends_all_proofs_whatever_is_read() {
    let late = Camera::steady(22).deviating(20, 2_600_000);
    let mut rig = Rig::at(200.0, vec![Camera::steady(22), late]);
    let readings = (1..=22).map(|pulse| Reading::at(pulse * 5 * MS - 1000));
    rig.host.readings = Some(readings.collect());
    let groups = rig.groups();
    let last = 22 * 5 * MS - 1000;
    let longest = 32_766 * 5 * MS;
    for (gap, pulses, is_lost) in [
        (longest, 22, false),
        (longest + 1, 22, true),
        (longest + 1, 50_000, true),
    ] {
        let mut run = rig.begin();
        for group in &groups[..=20] {
            run.observe(group).unwrap();
        }
        assert_eq!((run.compared_groups(), confirmed(&run).end), (21, 20));
        let read = run.try_to_read(&Reading::at(last + gap), pulses);
        let elapsed = Duration::from_nanos(gap as u64);
        let ambiguous = Err(PulseCountError::AmbiguousGap { elapsed });
        assert_eq!(read, if is_lost { ambiguous } else { Ok(()) });
        assert_eq!(run.is_counter_lost(), is_lost);
        run.observe(&groups[21]).unwrap();
        assert_eq!(judge(START..20, &run), SegmentProof::Proven);
        let expected = [SegmentProof::Proven, SegmentProof::Open][usize::from(is_lost)];
        assert_eq!(judge(20..21, &run), expected);
    }
}

#[test]
fn a_group_passed_on_late_still_contradicts_a_reading() {
    let mut rig = Rig::at(200.0, vec![Camera::steady(30); 2]);
    rig.host.readings = Some((1..=20).map(|p| Reading::at(p * 5 * MS - 1000)).collect());
    let mut groups = rig.groups();
    let mut run = rig.begin();
    for group in &groups[..29] {
        run.observe(group).unwrap();
    }
    run.read(&Reading::at(155 * MS), 29);
    // One camera is enough to show it.
    groups[29][1].as_mut().unwrap().timestamp_ns = None;
    run.observe(&groups[29]).unwrap_err();
    let fewer = Contradiction::FewerPulsesThanGroups {
        group: 29,
        pulses: 29,
    };
    assert_eq!(run.contradictions(), [fewer]);
    assert_eq!(judge(START..29, &run), SegmentProof::Refuted);
}

/// Group 29 finished transferring before the last good reading. It may reach the program
/// much later. Group 28 already placed the reading after 154 ms on the transfer clock.
#[test]
fn a_group_passed_on_after_counter_loss_can_refute_earlier_proofs() {
    let cases = [(29, 0, 0), (29, 0, 20 * MS), (31, 1_000_000, 0), (31, 0, 0)];
    for (count, early_ns, latency_ns) in cases {
        let mut rig = Rig::at(200.0, vec![Camera::steady(32); 2]);
        rig.host.readings = Some((1..=20).map(|p| Reading::at(p * 5 * MS - 1000)).collect());
        rig.host.latencies_ns = vec![0; 32];
        rig.host.latencies_ns[29] = latency_ns;
        rig.early_ns = vec![0; 32];
        rig.early_ns[29] = early_ns;
        let groups = rig.groups();
        let mut run = rig.begin();
        for group in &groups[..29] {
            run.observe(group).unwrap();
        }
        run.read(&Reading::at(155 * MS), count);
        for ms in [156, 157] {
            run.try_to_read(&Reading::at(ms * MS), 1000).unwrap_err();
        }
        assert!(run.is_counter_lost());
        assert_eq!(judge(START..29, &run), SegmentProof::Proven);
        run.observe(&groups[29]).unwrap();
        assert_eq!(run.compared_groups(), 29);
        if count == 29 {
            let fewer = Contradiction::FewerPulsesThanGroups {
                group: 29,
                pulses: 29,
            };
            assert_eq!(run.contradictions(), [fewer]);
        } else if early_ns > 0 {
            assert!(matches!(
                run.contradictions(),
                [Contradiction::FrameBeforePulse { group: 29, .. }]
            ));
        } else {
            assert_eq!(run.contradiction(), None);
            assert_eq!(judge(START..29, &run), SegmentProof::Proven);
            assert_eq!(judge(29..30, &run), SegmentProof::Open);
            continue;
        }
        assert_eq!(judge(START..29, &run), SegmentProof::Refuted);
    }
}

/// Group 29's pulse was shown by 145.2 ms. Neither the groups already passed on at
/// the reading nor group 29 itself put the reading that late on the transfer clock.
/// A queued group before it or the prompt receipt of the next group does.
#[test]
fn a_queued_group_can_place_an_earlier_reading_after_a_missing_pulse() {
    for (before, reading_ms, reveals) in [(27, 146, 29), (25, 147, 30)] {
        let mut rig = Rig::at(200.0, vec![Camera::steady(32); 2]);
        rig.host.readings = Some((1..=20).map(|p| Reading::at(p * 5 * MS - 1000)).collect());
        rig.host.latencies_ns = vec![0; 32];
        if reveals == 29 {
            rig.host.latencies_ns[29] = 20 * MS;
        } else {
            rig.host.latencies_ns[25..=29].fill(2 * MS);
        }
        let groups = rig.groups();
        for lose_counter in [false, true] {
            let mut run = rig.begin();
            for group in &groups[..before] {
                run.observe(group).unwrap();
            }
            run.read(&Reading::at(reading_ms * MS), 29);
            if lose_counter {
                for ms in [reading_ms + 1, reading_ms + 2] {
                    run.try_to_read(&Reading::at(ms * MS), 1000).unwrap_err();
                }
            }
            assert_eq!(run.is_counter_lost(), lose_counter);
            for group in &groups[before..reveals] {
                run.observe(group).unwrap();
            }
            assert_eq!(judge(START..before, &run), SegmentProof::Proven);
            run.observe(&groups[reveals]).unwrap();
            let fewer = Contradiction::FewerPulsesThanGroups {
                group: 29,
                pulses: 29,
            };
            assert_eq!(run.contradictions(), [fewer]);
            assert_eq!(judge(START..before, &run), SegmentProof::Refuted);
        }
    }
}

/// At 500 Hz, transfers 1 and 2 were delayed, ending at 4040 and 6040 us. With
/// exposure and readout together only 100 us, their pulses were shown by 4140 and
/// 6140 us. Group 3 ended at 6100 us and arrived at 6110 us, before the second
/// reading. That places the first reading after 4142 us and the second after
/// 6134 us. Only the first count is contradicted.
#[test]
fn a_queued_receipt_before_one_reading_can_refute_an_older_count() {
    let mut camera = Camera::steady(4).delayed(1, [1_940_000, 1_940_000]);
    (camera.exposure_us, camera.readout_us) = (50.0, 50.0);
    let mut rig = without_readings(Rig::at(500.0, vec![camera]));
    rig.host.latencies_ns = vec![0, 360_000, 50_000, 10_000];
    let groups = rig.groups();
    let mut run = rig.begin();
    run.read(&Reading::at(4_370_000), 1);
    for group in &groups[..2] {
        let _ = run.observe(group);
    }
    run.read(&Reading::at(6_150_000), 2);
    let _ = run.observe(&groups[2]);
    assert_eq!(run.contradiction(), None);
    let _ = run.observe(&groups[3]);
    let fewer = Contradiction::FewerPulsesThanGroups {
        group: 1,
        pulses: 1,
    };
    assert_eq!(run.contradictions(), [fewer]);
}

/// Group 2's pulse was shown by 6140 us and group 3's by 6200 us. Once the counter
/// reaches two the comparison of regular pulses has finished with group 2. A second
/// reading of two can still contradict that group, even if no more frames arrive.
#[test]
fn a_repeated_count_can_refute_a_group_that_left_the_queue() {
    let mut camera = Camera::steady(4).deviating(2, 1_940_000);
    (camera.exposure_us, camera.readout_us) = (50.0, 50.0);
    let rig = without_readings(Rig::at(500.0, vec![camera]));
    for began in [6_120_000, 6_000_000] {
        let mut run = rig.begin();
        for group in rig.groups() {
            run.observe(&group).unwrap();
        }
        let first = Reading {
            began: 1_000_000,
            ..Reading::at(6_110_000)
        };
        run.read(&first, 1);
        // The reading began either after group 2 was received or while it was on its way.
        let second = Reading {
            began,
            ..Reading::at(6_120_000)
        };
        run.read(&second, 2);
        assert_eq!(run.contradiction(), None);
        run.read(&Reading::at(6_170_000), 2);
        let fewer = Contradiction::FewerPulsesThanGroups {
            group: 2,
            pulses: 2,
        };
        assert_eq!(run.contradictions(), [fewer]);
    }
}

/// Reading two still leaves groups 2, 3 and 4 uncounted. A rise to three
/// accounts for group 2 alone. Group 3's pulse was shown by 8140 us. Group
/// 4's receipt places only the later reading of three after that time.
#[test]
fn a_rising_count_must_still_explain_the_next_uncounted_group() {
    let mut camera = Camera::steady(5).delayed(2, [1_940_000, 1_940_000]);
    (camera.exposure_us, camera.readout_us) = (50.0, 50.0);
    let rig = without_readings(Rig::at(500.0, vec![camera]));
    for us in [8130, 8170] {
        let mut run = rig.begin();
        // The delay already makes the pairing uncertain. Later counter readings
        // must still reveal any contradiction with those frames.
        for group in rig.groups() {
            let _ = run.observe(&group);
        }
        assert_eq!(
            run.fault().unwrap().cause,
            PairingFaultCause::UnexplainedInterval
        );
        let first = Reading {
            began: 1_000_000,
            ..Reading::at(3_990_000)
        };
        let second = Reading {
            began: 4_000_000,
            ..Reading::at(6_120_000)
        };
        run.read(&first, 1);
        run.read(&second, 2);
        assert_eq!(run.contradiction(), None);
        run.read(&Reading::at(us * 1000), 3);
        if us == 8130 {
            assert_eq!(run.contradiction(), None);
        } else {
            let fewer = Contradiction::FewerPulsesThanGroups {
                group: 3,
                pulses: 3,
            };
            assert_eq!(run.contradictions(), [fewer]);
        }
    }
}

/// The readings reach us in order after the last group, but only their
/// lower time bounds constrain the pulses they missed. At 7 ms the count
/// must include pulse 3 (shown by 6.2 ms), even with no pairing fault.
#[test]
fn a_rising_count_can_contradict_steady_groups() {
    let mut camera = Camera::steady(5);
    (camera.exposure_us, camera.readout_us) = (50.0, 50.0);
    let rig = without_readings(Rig::at(500.0, vec![camera]));
    check_three_counts(&rig, 8_110_000, 3_900_000, [6_100_000, 7_000_000]);
}

/// Group 3 arrived at 6.1 ms, before the second reading began. Counting
/// group 2 still leaves group 3's pulse, shown by 6.2 ms, unaccounted for.
/// The delayed receipt of group 4 cannot establish the contradiction alone.
#[test]
fn a_rising_count_can_miss_a_group_received_before_the_previous_reading() {
    let mut camera = Camera::steady(5).deviating(2, 1_940_000);
    (camera.exposure_us, camera.readout_us) = (50.0, 50.0);
    let mut rig = without_readings(Rig::at(500.0, vec![camera]));
    rig.host.latencies_ns = vec![0, 0, 0, 0, 2 * MS];
    check_three_counts(&rig, 10_110_000, 6_120_000, [6_180_000, 6_300_000]);
}

/// Group 1 arrived at 13.68 ms, placing the 15.5 ms reading after 15.27 ms.
/// Group 2 would be stronger for a reading after its receipt at 18.68 ms,
/// but here places the reading only after 15.10 ms. Group 3's pulse was
/// shown by 15.2 ms.
#[test]
fn a_reading_can_begin_between_receipts_of_already_counted_groups() {
    let rig = without_readings(Rig::at(200.0, vec![Camera::steady(5)]));
    check_three_counts(&rig, 28_690_000, 9_000_000, [15_400_000, 15_500_000]);
}

/// The counter is sampled after all five groups. The lower bounds may overlap.
fn check_three_counts(rig: &Rig, first: i64, second_began: i64, third_begins: [i64; 2]) {
    for began in third_begins {
        let mut run = rig.begin();
        for group in rig.groups() {
            run.observe(&group).unwrap();
        }
        let reading = |began, ended| Reading {
            began,
            ..Reading::at(ended)
        };
        run.read(&reading(1_000_000, first), 1);
        run.read(&reading(second_began, first + 10_000), 2);
        assert_eq!(run.contradiction(), None);
        run.read(&reading(began, first + 20_000), 3);
        if began == third_begins[0] {
            assert_eq!(run.contradiction(), None);
        } else {
            let fewer = Contradiction::FewerPulsesThanGroups {
                group: 3,
                pulses: 3,
            };
            assert_eq!(run.contradictions(), [fewer]);
        }
    }
}

/// The first reading found 30 pulses after 162 ms on the transfer clock. The next one
/// reached the program after a delayed group. Even if it counted one more pulse, it
/// still had to count the pulse of group 31, shown by 155.2 ms.
#[test]
fn a_later_count_keeps_the_time_bound_from_an_earlier_group() {
    let mut rig = Rig::at(200.0, vec![Camera::steady(32); 2]);
    rig.host.readings = Some((1..=20).map(|p| Reading::at(p * 5 * MS - 1000)).collect());
    rig.host.latencies_ns = vec![0; 32];
    rig.host.latencies_ns[29] = 20 * MS;
    let mut groups = rig.groups();
    // Nothing about the time of this pulse is known until the group after it.
    for frame in groups[30].iter_mut().flatten() {
        frame.timestamp_ns = None;
    }
    for count in [30, 31] {
        let mut run = rig.begin();
        for group in &groups[..29] {
            run.observe(group).unwrap();
        }
        run.read(&Reading::at(164 * MS), 30);
        run.observe(&groups[29]).unwrap();
        run.read(&Reading::at(165 * MS), count);
        for ms in [166, 167] {
            run.try_to_read(&Reading::at(ms * MS), 1000).unwrap_err();
        }
        assert!(run.is_counter_lost());
        run.observe(&groups[30]).unwrap_err();
        assert_eq!(judge(START..29, &run), SegmentProof::Proven);
        run.observe(&groups[31]).unwrap_err();
        let fewer = Contradiction::FewerPulsesThanGroups {
            group: 31,
            pulses: count as u64,
        };
        assert_eq!(run.contradictions(), [fewer]);
        assert_eq!(judge(START..29, &run), SegmentProof::Refuted);
    }
}

/// Group 28 ended and arrived at 148.68 ms. Confirming count 33 retires
/// that group, but the 180 ms reading is still at least 176.085 ms (less
/// rounding) on the transfer clock. Group 35 was shown by 175.2 ms.
#[test]
fn a_retired_transfer_can_refute_a_later_count_after_counter_loss() {
    let mut rig = Rig::at(200.0, vec![Camera::steady(36); 2]);
    rig.host.readings = Some((1..=20).map(|p| Reading::at(p * 5 * MS - 1000)).collect());
    rig.host.latencies_ns = vec![0; 36];
    rig.host.latencies_ns[29] = 10 * MS;
    rig.host.latencies_ns[30..].fill(20 * MS);
    let groups = rig.groups();
    for ms in [178, 180] {
        let mut run = rig.begin();
        for group in &groups[..30] {
            run.observe(group).unwrap();
        }
        run.read(&Reading::at(164 * MS), 33);
        run.read(&Reading::at(169 * MS), 34);
        run.read(&Reading::at(ms * MS), 35);
        for at in [181, 182] {
            run.try_to_read(&Reading::at(at * MS), 1000).unwrap_err();
        }
        assert!(run.is_counter_lost());
        for group in &groups[30..35] {
            run.observe(group).unwrap();
        }
        assert_eq!(judge(START..29, &run), SegmentProof::Proven);
        run.observe(&groups[35]).unwrap();
        if ms == 178 {
            assert_eq!(run.contradiction(), None);
            assert_eq!(judge(START..29, &run), SegmentProof::Proven);
        } else {
            let fewer = Contradiction::FewerPulsesThanGroups {
                group: 35,
                pulses: 35,
            };
            assert_eq!(run.contradictions(), [fewer]);
            assert_eq!(judge(START..29, &run), SegmentProof::Refuted);
        }
    }
}

/// The reading before pulse 29 did not count it, and its frames ended too soon for that pulse.
/// The second fact says more.
#[test]
fn a_frame_that_came_too_early_is_reported_before_the_count() {
    let mut rig = Rig::at(200.0, vec![Camera::steady(30); 2]);
    rig.early_ns = vec![0; 30];
    rig.early_ns[29] = 4_000_000;
    let readings = (1..30).map(|pulse| Reading::at(pulse * 5 * MS - 1000));
    rig.host.readings = Some(readings.collect());
    let (run, _, _) = play(&rig);
    let early = run.contradictions();
    assert!(
        matches!(early, [Contradiction::FrameBeforePulse { group: 29, .. }]),
        "{early:?}"
    );
}

/// The counter shows the first pulse 0.1 ms later than all others, and its frames end 0.1 ms
/// sooner. No other frame does.
#[test]
fn the_first_frame_does_not_need_the_later_end_bound() {
    let mut camera = Camera::steady(20);
    (camera.exposure_us, camera.readout_us) = (1000.0, 4200.0);
    let mut rig = Rig::at(200.0, vec![camera; 2]);
    rig.counter_ns = vec![130_000; 20];
    rig.counter_ns[0] = 230_000;
    rig.early_ns = vec![0; 20];
    rig.early_ns[0] = 100_000;
    rig.host.readings = Some(vec![Reading::at(5_129_000), Reading::at(5_150_000)]);
    let (run, _, _) = play(&rig);
    assert_eq!(run.contradiction(), None);
}

#[test]
fn a_lost_counter_ends_new_proofs_and_keeps_the_others() {
    let (mut run, next) = settled(18);
    run.try_to_read(&Reading::at(94 * MS), 1000).unwrap_err();
    assert!(!run.is_counter_lost());
    run.try_to_read(&Reading::at(95 * MS), 1001).unwrap_err();
    assert!(run.is_counter_lost());
    run.observe(&next.map(Some)).unwrap();
    assert_eq!(confirmed(&run), START..19);
    assert_eq!(judge(START..18, &run), SegmentProof::Proven);
    assert_eq!(judge(START..19, &run), SegmentProof::Open);
    // Neither a right value nor the counts at the stop change that.
    run.try_to_read(&Reading::at(99 * MS), 20).unwrap_err();
    run.stop_counted(19, &[19, 19], false);
    assert_eq!(judge(START..18, &run), SegmentProof::Proven);
    assert_eq!(judge(START..19, &run), SegmentProof::Open);
}

/// Camera 1 is 2.6 ms late in group 20. The pulse counter shows at once that it has skipped
/// nothing, but the timestamps only one group later.
#[test]
fn a_group_that_the_timestamps_confirm_after_the_loss_is_not_proven() {
    let late = Camera::steady(30).deviating(20, 2_600_000);
    let rig = Rig::at(200.0, vec![Camera::steady(30), late]);
    for is_lost in [false, true] {
        let mut run = rig.begin();
        let groups = rig.groups();
        for group in &groups[..=20] {
            run.observe(group).unwrap();
        }
        assert_eq!((run.compared_groups(), confirmed(&run)), (21, START..20));
        if is_lost {
            for ms in [112, 113] {
                run.try_to_read(&Reading::at(ms * MS), 1000).unwrap_err();
            }
        }
        run.observe(&groups[21]).unwrap();
        assert_eq!(confirmed(&run), START..22);
        let expected = [SegmentProof::Proven, SegmentProof::Open][usize::from(is_lost)];
        assert_eq!(judge(START..21, &run), expected);
    }
}

/// The pulses come 2 ms sooner after the counter and the generator have started again. Against
/// the readings before, that would be a contradiction.
#[test]
fn frames_after_the_loss_of_the_counter_refute_nothing() {
    let mut rig = Rig::at(200.0, vec![Camera::steady(40); 2]);
    rig.moved_ns = Some((30, 2 * MS));
    let truths = (1..30).map(|pulse| Reading::at(pulse * 5 * MS - 1000));
    let restarted = [149, 151].map(|ms| Reading {
        told: Some(7),
        ..Reading::at(ms * MS)
    });
    rig.host.readings = Some(truths.chain(restarted).collect());
    let (run, _, fault) = play(&rig);
    assert_eq!((fault, run.contradiction()), (None, None));
    assert_eq!(judge(START..28, &run), SegmentProof::Proven);
}

#[test]
fn a_single_value_that_cannot_be_true_does_no_harm() {
    let (mut run, next) = settled(18);
    run.try_to_read(&Reading::at(94 * MS), 1000).unwrap_err();
    run.observe(&next.map(Some)).unwrap();
    assert_eq!(judge(START..19, &run), SegmentProof::Proven);
    run.read(&Reading::at(99 * MS), 20);
    assert!(!run.is_counter_lost());
    // A generator that stops is not lost either.
    run.read(&Reading::at(130 * MS), 20);
    assert!(!run.is_counter_lost());
}

/// The counter is also lost if its baseline is no value of it, and if a wrap may have gone
/// unnoticed until the stop.
#[test]
fn a_loss_is_known_at_the_baseline_and_at_the_stop() {
    let rate = FrameRate::from_hz(200.0).unwrap();
    let capture = CaptureId(7);
    let reading = BoundaryReading {
        capture,
        pulse_count: 1 << 16,
        cameras: vec![CameraDeliveries {
            received: 0,
            queued: 0,
        }],
    };
    let baseline = QuietBoundary::settled(&reading, reading.clone()).unwrap();
    let timing = [Camera::steady(1).timing()];
    let run = PulseRun::begin(capture, rate, &timing, baseline, HostNanos(0)).unwrap();
    assert!(run.is_counter_lost());

    let (mut run, next) = settled(18);
    run.stop_counted(19, &[19, 19], true);
    assert!(run.is_counter_lost());
    // This group was received before and is passed on late.
    run.observe(&next.map(Some)).unwrap();
    assert_eq!(judge(START..18, &run), SegmentProof::Proven);
    assert_eq!(judge(START..19, &run), SegmentProof::Open);
}

/// The generator starts again at pulse 30 and counts from 0. Its pulses come 2.6 ms sooner than
/// before. Camera 0 skips that pulse and camera 1 the next one, so group 30 shows two pulses.
/// Camera 1 is late just then, so the timestamps show nothing.
#[test]
fn a_generator_that_starts_again_with_its_counter_proves_nothing() {
    let camera = || Camera::steady(40);
    let late = camera().skipping(&[31]).deviating(30, 2_600_000);
    let mut rig = Rig::at(200.0, vec![camera().skipping(&[30]), late]);
    rig.moved_ns = Some((30, 2_600_000));
    let truths = (1..30).map(|pulse| Reading::at(pulse * 5 * MS - 1000));
    // A counter that starts again shows a value that is 65530 below the first one.
    let restarted = [(148, 1), (151, 1)].map(|(ms, pulses)| Reading {
        told: Some(pulses + 6),
        ..Reading::at(ms * MS)
    });
    rig.host.readings = Some(truths.chain(restarted).collect());
    let (run, _, fault) = play(&rig);
    assert_eq!(fault, None);
    assert!(rig.is_torn(30) && confirmed(&run).contains(&30));
    assert!(run.is_counter_lost());
    assert_eq!(run.contradiction(), None);
    assert_eq!(judge(START..28, &run), SegmentProof::Proven);
    assert_eq!(judge(30..31, &run), SegmentProof::Open);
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
    assert_eq!(judge(START..30, &run), SegmentProof::Proven);
    rig.stop(&mut run);
    assert_eq!(judge(START..30, &run), SegmentProof::Proven);
    assert_eq!(judge(START..31, &run), SegmentProof::Refuted);
    assert!(!run.has_contradiction());
    // Too many frames cannot be true.
    let (mut run, _, _) = play(&rig);
    rig.stop_with(&mut run, &[58, 61]);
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
            cameras: 1,
            reason: UnsettledReason::DifferentCaptures { earlier: other },
        })
    );
    let rate = FrameRate::from_hz(200.0).unwrap();
    let begin = |cameras: &[CameraTiming], capture| {
        let baseline = settled(capture, capture).unwrap();
        PulseRun::begin(own, rate, cameras, baseline, HostNanos(1_000_000_000)).err()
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
        let unsettled = Unsettled {
            capture,
            cameras: 2,
            reason,
        };
        assert_eq!(run.give_up(unsettled), refused);
        assert_eq!(run.audit(), None);
    }
}

/// Timestamps that say nothing, from the one of the frame before.
fn unusable_clocks() -> [fn(Option<DeviceNanos>) -> Option<DeviceNanos>; 4] {
    [
        |_| None,
        |_| Some(DeviceNanos(0)),
        |before| before,
        |before| before.map(|DeviceNanos(ns)| DeviceNanos(ns - 1)),
    ]
}

#[test]
fn an_unusable_clock_proves_nothing_about_the_groups_before_it() {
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
        assert_eq!(fault.first_group() as usize, failing);
        assert!(rig.is_torn(START) && confirmed(&run).contains(&START));
        assert_eq!(judge(START..failing, &run), SegmentProof::Refuted);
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
fn no_fault_takes_back_what_was_compared_before() {
    let first = START + 23;
    let all = START + 63;
    let steady = || Camera::steady(all);
    let backlog = || steady().delayed(first, (0..9).map(|n| 5_970_000 - n * 600_000));
    let mut rigs = vec![
        // Every frame is delivered, but this delay is not a permitted one.
        Rig::at(
            200.0,
            vec![steady(), steady().delayed(first, [4_500_000; 3])],
        ),
        losing_triggers(all, &[first, first + 9]),
    ];
    rigs.extend((0..9).map(|into| {
        let skipping = backlog().skipping(&[first + into]);
        Rig::at(200.0, vec![steady(), skipping])
    }));
    for (hz, pulse, ns) in [
        (200.0, first - 1, 1_300_000),
        (700.0, first - 1, 370_000),
        (200.0, first + 1, -1_300_000),
        (700.0, first + 1, -370_000),
        (200.0, first + 1, 2 * MS),
    ] {
        let skipping = steady().skipping(&[first]);
        let deviating = skipping.clone().deviating(pulse, ns);
        for others in [steady(), skipping] {
            rigs.push(Rig::at(hz, vec![others, deviating.clone()]));
        }
    }
    for rig in rigs {
        let (mut run, _, fault) = play(&rig);
        let segment = START..first - 1;
        assert!(fault.is_some());
        assert_eq!(judge(segment.clone(), &run), SegmentProof::Proven);
        assert_eq!(
            judge_after_the_stop(segment, &mut run, &rig),
            SegmentProof::Proven
        );
        assert!(!run.has_contradiction());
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

/// After group 5 one camera shows pulse 11 and the other pulse 6. No permitted delay lasts
/// for five periods at 50 Hz.
#[test]
fn counts_that_agree_do_not_prove_a_group_with_a_lag_that_no_delay_explains() {
    let first = Camera::steady(12).skipping(&[7, 8, 9, 10, 11]);
    let second = Camera::steady(12).skipping(&[6, 7, 8, 9, 10]);
    let rig = without_readings(Rig::at(50.0, vec![first, second]));
    let (mut run, _, _) = play(&rig);
    assert!(rig.is_torn(6));
    run.stop_counted(7, &[7, 7], false);
    assert_eq!(judge(6..7, &run), SegmentProof::Refuted);
    // It is the last group, so nothing that comes later shows it.
    assert_eq!(run.received_groups(), 7);
}

/// Camera 1 skips pulse 6, and its next frames come 46, 42, 38 and 34 ms after those of
/// their groups. A delay ends with the fifth frame at the latest. That frame has to come at
/// most 20 ms after its group, so no delay leaves the fourth one 34 ms behind.
#[test]
fn a_skip_is_found_as_soon_as_no_delay_can_end_in_time() {
    let second = Camera::steady(12)
        .skipping(&[6])
        .delayed(7, [26 * MS, 22 * MS, 18 * MS, 14 * MS]);
    let fault = fault(&Rig::at(50.0, vec![Camera::steady(12), second]));
    assert_eq!(fault.cause, different(&[1]));
    assert_eq!((fault.first_group(), fault.groups.len()), (6, 4));
}

/// What ends the frames of a camera twice before the pulses stop.
#[derive(Clone, Copy, Debug)]
enum Loss {
    /// The driver loses a frame, which the next number shows.
    Gap,
    Silence,
}

#[test]
fn a_second_loss_before_the_stop_is_no_contradiction() {
    let all = START + 30;
    let [first, second] = [START + 10, START + 20];
    for losses in [
        [(0, Loss::Gap), (1, Loss::Gap)],
        [(0, Loss::Gap), (0, Loss::Gap)],
        [(0, Loss::Silence), (1, Loss::Gap)],
        [(0, Loss::Gap), (1, Loss::Silence)],
    ] {
        let lost = |camera| {
            let gaps = losses.iter().zip([first, second]);
            let gaps = gaps.filter(|((of, loss), _)| *of == camera && matches!(loss, Loss::Gap));
            gaps.map(|(_, pulse)| pulse).collect::<Vec<_>>()
        };
        let cameras = [0, 1].map(|camera| Camera::steady(all).skipping(&lost(camera)));
        let rig = Rig::at(200.0, cameras.to_vec());
        let mut received = cameras.map(|camera| camera.answered().len());
        let mut groups = rig.groups();
        for ((camera, loss), from) in losses.into_iter().zip([first, second]) {
            match loss {
                Loss::Gap => {
                    for group in &mut groups[from..] {
                        group[camera].as_mut().unwrap().number += 1;
                    }
                }
                Loss::Silence => {
                    received[camera] = from;
                    for group in &mut groups[from..] {
                        group[camera] = None;
                    }
                }
            }
        }
        let play = |rig: &Rig| {
            let mut run = rig.begin();
            for group in &groups {
                let _ = run.observe(group);
            }
            run
        };
        for (rig, before) in [
            (rig.clone(), SegmentProof::Proven),
            (without_readings(rig.clone()), SegmentProof::Refuted),
        ] {
            let mut run = play(&rig);
            let fault = run.fault().unwrap();
            assert_eq!(fault.first_group() as usize, first);
            for stop in [false, true] {
                if stop {
                    run.stop_counted(all, &received, false);
                }
                assert!(!run.has_contradiction(), "{losses:?}");
                assert_eq!(judge(START..first, &run), before);
                assert_eq!(judge(START..first + 1, &run), SegmentProof::Refuted);
            }
        }
        // More frames than pulses still cannot be true.
        let mut run = play(&rig);
        received[1] = all + 1;
        run.stop_counted(all, &received, false);
        assert!(run.has_contradiction(), "{losses:?}");
        assert_eq!(judge(START..first, &run), SegmentProof::Refuted);
    }
}

#[test]
fn cameras_that_may_have_skipped_equally_many_pulses_are_not_called_different() {
    // Both skip ten. The second frame after them is so late that it could be eleven.
    let camera = Camera::steady(33).skipping(&Vec::from_iter(20..30));
    let deviating = camera.clone().deviating(31, 2_495_000);
    let equal = Rig::at(200.0, vec![camera.clone(), deviating]);
    assert_eq!(fault(&equal).cause, PairingFaultCause::UnexplainedInterval);
}

#[test]
fn a_common_skip_with_isolated_delays_stays_common() {
    let camera = Camera::steady(24).skipping(&[20]);
    let left = camera.clone().deviating(22, 4 * MS);
    let right = camera.deviating(21, 500_000);
    let rig = Rig::at(200.0, vec![left, right]);
    assert!((0..23).all(|group| !rig.is_torn(group)));
    assert_eq!(fault(&rig).cause, PairingFaultCause::UnexplainedInterval);
}

/// If two cameras that skip different pulses send their frames at the same times as two that
/// skip the same one, nothing can tell which of both it was.
#[test]
fn no_camera_is_blamed_if_a_common_skip_gives_the_same_times() {
    let steady = Camera::steady(24);
    let late = |first, periods: &[i64]| {
        let delays = periods.iter().map(|periods| periods * 5 * MS);
        steady.clone().delayed(first, delays)
    };
    let skipping = |pulses: &[usize]| steady.clone().skipping(pulses);
    for (different, common, last) in [
        // One pulse and two. Instead both skip the second one after a delay.
        (
            [skipping(&[20]), skipping(&[20, 21])],
            [
                late(20, &[1]).skipping(&[21]),
                late(20, &[2, 0, 1]).skipping(&[21]),
            ],
            21,
        ),
        // The first pulse and none. Instead both start late.
        (
            [skipping(&[0]), skipping(&[])],
            [
                late(0, &[2, 0, 1]).skipping(&[1]),
                late(0, &[1]).skipping(&[1]),
            ],
            1,
        ),
    ] {
        let different = Rig::at(200.0, different.to_vec());
        let common = Rig::at(200.0, common.to_vec());
        // Relative to the first transfer, because nobody knows the time of the first pulse.
        let times = |rig: &Rig| {
            let ns = |frame: Option<Delivery>| frame.unwrap().timestamp_ns.unwrap().0;
            let groups = &rig.groups()[..=last];
            let first = groups[0].iter().map(|&frame| ns(frame)).min().unwrap();
            let frames = groups.iter().flatten();
            frames.map(|&frame| ns(frame) - first).collect::<Vec<_>>()
        };
        assert_eq!(times(&different), times(&common));
        assert!(different.is_torn(last) && !common.is_torn(last));
        for rig in [different, common] {
            let fault = fault(&rig);
            assert_eq!(fault.cause, PairingFaultCause::UnexplainedInterval);
            assert_eq!(fault.groups.last().unwrap().group as usize, last);
        }
    }
}

/// Both cameras catch up over sixteen frames, then skip the pulse that would
/// have established the expected time. Only the right camera looks late.
#[test]
fn a_common_skip_after_a_delayed_start_does_not_identify_one_camera() {
    let delays = (0..16).rev().map(|n| 3_250_000 + n * 300_000);
    let left = Camera::steady(24).delayed(0, delays).skipping(&[16]);
    let right = left.clone().delayed(17, [1_500_000; 7]);
    let rig = Rig::at(200.0, vec![left, right]);
    let (run, _, fault) = play(&rig);
    let fault = fault.unwrap();
    assert!((0..=17).all(|group| !rig.is_torn(group)));
    assert_eq!(fault.first_group(), 16);
    assert_eq!(fault.cause, PairingFaultCause::UnexplainedInterval);
    assert_eq!(judge(START..18, &run), SegmentProof::Refuted);
}

/// The left camera skipped the first pulse. The right camera answers every
/// pulse, but starts a period late and falls another period behind.
#[test]
fn a_long_delay_does_not_blame_the_camera_that_skipped_nothing() {
    let left = Camera::steady(30).skipping(&[0]);
    let right = Camera::steady(30)
        .delayed(0, [5 * MS; 20])
        .delayed(20, [10 * MS; 10]);
    let rig = Rig::at(200.0, vec![left, right]);
    let (run, _, fault) = play(&rig);
    let fault = fault.unwrap();
    assert_eq!((rig.pulse(0, 20), rig.pulse(1, 20)), (21, 20));
    assert_eq!(fault.first_group(), 20);
    assert_eq!(fault.cause, PairingFaultCause::UnexplainedInterval);
    assert_eq!(fault.kind(), "frame-trigger-correspondence");
    assert!(
        fault
            .reason(&["left", "right"])
            .contains("Late transfers for right do not show")
    );
    assert_eq!(fault.groups[0].frames[1].interval_ns, Some(10 * MS));
    assert_eq!(judge(START..21, &run), SegmentProof::Refuted);
}

/// A camera can deliver every image one period later than expected. Before
/// the final counts this looks just like skipping the first late pulse.
#[test]
fn a_sustained_transfer_delay_does_not_prove_a_skipped_pulse() {
    let delayed = Camera::steady(30).delayed(20, [5 * MS; 10]);
    let rig = Rig::at(200.0, vec![Camera::steady(30), delayed]);
    let late = fault(&rig);
    let skip = Camera::steady(30).skipping(&[20]);
    let missed = fault(&Rig::at(200.0, vec![Camera::steady(30), skip]));
    assert!((0..30).all(|group| !rig.is_torn(group)));
    assert_eq!(late.groups, missed.groups);
    assert_eq!(late.cause, different(&[1]));
    let reason = late.reason(&["left", "right"]);
    assert!(
        reason.contains("cannot verify Frame Trigger correspondence"),
        "{reason}"
    );
    assert!(reason.contains("right"), "{reason}");
}

/// The same relative timestamps are possible when the right camera skipped
/// pulse 20. A comparison with the counter distinguishes the two runs.
#[test]
fn naming_a_camera_needs_evidence_for_the_other_frames() {
    let cameras = vec![Camera::steady(30), Camera::steady(30).skipping(&[20])];
    let rig = Rig::at(200.0, cameras);
    let known = fault(&rig);
    assert_eq!(known.cause, different(&[1]));
    let (mut run, _, uncertain) = play(&without_readings(rig));
    let uncertain = uncertain.unwrap();
    assert_eq!(uncertain.first_group(), known.first_group());
    assert_eq!(uncertain.cause, PairingFaultCause::UnexplainedInterval);
    // A delayed reading cannot change a fault that has already been reported.
    run.read(&Reading::at(114 * MS), 23);
    assert_eq!(run.fault(), Some(&uncertain));
    assert_eq!(judge(START..21, &run), SegmentProof::Refuted);
}

/// Camera 1 may have skipped the same pulse if its last frame has no timestamp, even if it was
/// on time while camera 0 was already delayed.
#[test]
fn a_missing_timestamp_does_not_make_a_common_skip_the_fault_of_one_camera() {
    let camera = Camera::steady(24).skipping(&[21]);
    let delayed = camera.clone().deviating(20, 5 * MS);
    for (left, last) in [(camera.clone(), 22), (delayed, 21)] {
        let rig = Rig::at(200.0, vec![left, camera.clone()]);
        let mut groups = rig.groups();
        groups[last][1].as_mut().unwrap().timestamp_ns = None;
        let mut run = rig.begin();
        for group in &groups[..last] {
            run.observe(group).unwrap();
        }
        let fault = run.observe(&groups[last]).unwrap_err();
        assert!((0..=last).all(|group| !rig.is_torn(group)));
        assert_eq!(fault.cause, PairingFaultCause::UnexplainedInterval);
        assert_eq!(judge(START..20, &run), SegmentProof::Proven);
    }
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
    let spread = PulseRun::jitter_bound_ns(FrameRate::from_hz(200.0).unwrap());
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
        let delay = PulseRun::longest_delay(rate) as usize;
        let period = rate.period_ns();
        let early = 1 - PulseRun::jitter_bound_ns(rate);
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
        let delay = PulseRun::longest_delay(rate) as usize;
        let settling = PulseRun::settling_groups(rate) as usize;
        let spread = PulseRun::jitter_bound_ns(rate) - 1;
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
