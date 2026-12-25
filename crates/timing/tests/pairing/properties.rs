//! The guarantees stated on `PairingMonitor`, on simulated camera groups that
//! use the documented bounds in full.

use std::collections::BTreeSet;

use cam_recorder_timing::{
    FrameRate, PairingFaultCause, PairingMonitor, SegmentProof, judge_segment,
};
use proptest::prelude::*;

use crate::simulator::{Camera, Rig};

const START: usize = PairingMonitor::SETTLING_GROUPS as usize;
const LONGEST_DELAY: usize = PairingMonitor::LONGEST_DELAY as usize;

/// What happens to the frames of a camera, one item after the other.
#[derive(Clone, Debug)]
enum Stretch {
    /// Position within the window of regular deviations.
    Regular(f64),
    /// Position of the last frame between the earliest regular one and the
    /// latest that still arrives before its successor, and how much closer it
    /// came than the frame before it, for every earlier frame.
    Delay { last: f64, steps: Vec<f64> },
}

fn stretch() -> impl Strategy<Value = Stretch> {
    let steps = prop::collection::vec(0.0..1.0_f64, 0..LONGEST_DELAY);
    prop_oneof![
        9 => (0.0..=1.0_f64).prop_map(Stretch::Regular),
        1 => (0.0..1.0_f64, steps).prop_map(|(last, steps)| Stretch::Delay { last, steps }),
    ]
}

fn deviations(
    stretches: Vec<Stretch>,
    pulses: usize,
    earliest: f64,
    spread: f64,
    period: f64,
) -> Vec<i64> {
    let mut deviations = Vec::with_capacity(pulses + LONGEST_DELAY);
    let mut delayed = false;
    for stretch in stretches {
        match stretch {
            // Every delay ends with at least one regular frame.
            Stretch::Delay { last, steps } if !delayed => {
                let last = earliest + last * 0.999 * period;
                let mut delay: Vec<f64> = vec![last];
                for step in steps {
                    // 0.05 periods are required. The rest covers the generator.
                    let step = (0.0503 + 0.2 * step) * period;
                    delay.push(delay[delay.len() - 1] + step);
                }
                deviations.extend(delay.iter().rev().map(|&ns| ns as i64));
                delayed = true;
            }
            Stretch::Regular(position) => {
                deviations.push((earliest + position * spread) as i64);
                delayed = false;
            }
            Stretch::Delay { last, .. } => {
                deviations.push((earliest + last * spread) as i64);
                delayed = false;
            }
        }
    }
    deviations.truncate(pulses);
    deviations
}

/// A group of 2 to 4 cameras without skips. All regular deviations of a run lie
/// within a window as wide as the bound, and delays last up to the longest one.
fn jittering_rig() -> impl Strategy<Value = Rig> {
    let shape = (2_usize..=4, START + 1..90, 60.0..700.0_f64);
    shape.prop_flat_map(|(cameras, pulses, rate_hz)| {
        let rate = FrameRate::from_hz(rate_hz).unwrap();
        // Rounding of the simulated timestamps takes up to 2 ns.
        let spread = (PairingMonitor::jitter_bound_ns(rate) - 2) as f64;
        let period = rate.period_ns() as f64;
        let camera = (
            100.0..5000.0_f64,
            500.0..7000.0_f64,
            prop::collection::vec(stretch(), pulses),
        );
        (
            // Part of the window that lies before the expected time.
            0.0..=1.0_f64,
            -190.0..190.0_f64,
            prop::collection::vec(camera, cameras),
        )
            .prop_map(move |(early, slow_ppm, cameras)| {
                let earliest = -early * spread;
                let cameras = cameras
                    .into_iter()
                    .map(|(exposure_us, readout_us, stretches)| Camera {
                        exposure_us,
                        readout_us,
                        skipped: BTreeSet::new(),
                        deviations: deviations(stretches, pulses, earliest, spread, period),
                    });
                Rig {
                    rate_hz,
                    slow_ppm,
                    cameras: cameras.collect(),
                }
            })
    })
}

/// Feeds a rig and checks after every group that nothing false is confirmed or
/// called on time. Returns the monitor and the group at which it stopped.
fn check_claims(rig: &Rig) -> Result<(PairingMonitor, Option<usize>), TestCaseError> {
    let mut monitor = rig.monitor();
    let mut resolved = START;
    for (index, group) in rig.groups().iter().enumerate() {
        let result = monitor.observe(group);
        let confirmed = monitor.confirmed();
        prop_assert_eq!(confirmed.start as usize, START);
        let end = confirmed.end as usize;
        for group in resolved..end {
            prop_assert!(!rig.is_torn(group), "confirmed torn group {}", group);
        }
        prop_assert!(end >= resolved);
        resolved = end;
        match result {
            Ok(status) => {
                prop_assert_eq!(&status.confirmed, &confirmed);
                prop_assert!(index < end + LONGEST_DELAY);
                if index >= START {
                    prop_assert_eq!(end > index, status.late.is_empty());
                }
            }
            Err(fault) => {
                prop_assert!(fault.first_group() as usize >= end || confirmed.is_empty());
                prop_assert!(fault.groups.len() <= LONGEST_DELAY + 1);
                for evidence in &fault.groups {
                    let group = evidence.group as usize;
                    let frames = evidence.frames.iter().enumerate();
                    let shown: BTreeSet<usize> = frames
                        .filter(|(_, frame)| frame.on_time)
                        .map(|(camera, _)| rig.pulse(camera, group))
                        .collect();
                    prop_assert!(shown.len() <= 1, "group {} shows {:?}", group, shown);
                }
                return Ok((monitor, Some(index)));
            }
        }
    }
    Ok((monitor, None))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    #[test]
    fn jitter_and_delays_within_the_bounds_are_never_reported(rig in jittering_rig()) {
        let (_, stopped) = check_claims(&rig)?;
        prop_assert_eq!(stopped, None);
    }

    #[test]
    fn a_single_skip_is_always_reported_and_never_confirmed(
        mut rig in jittering_rig(),
        camera in any::<prop::sample::Index>(),
        pulse in any::<prop::sample::Index>(),
    ) {
        let camera = camera.index(rig.cameras.len());
        let pulse = pulse.index(rig.cameras[camera].deviations.len());
        rig.cameras[camera].skipped.insert(pulse);
        let groups = rig.groups().len();
        let (monitor, stopped) = check_claims(&rig)?;
        prop_assert!(monitor.confirmed().end as usize <= pulse.max(START));
        let latest = pulse.max(START) + LONGEST_DELAY;
        if latest < groups {
            prop_assert!(stopped.is_some_and(|group| group <= latest));
        }
        if let Some(fault) = monitor.fault() {
            prop_assert!(fault.first_group() as usize <= pulse.max(START));
            prop_assert!(fault.first_group() as usize + LONGEST_DELAY >= pulse);
            prop_assert_eq!(
                &fault.cause,
                &PairingFaultCause::DifferentFrameTriggers { cameras: vec![camera] }
            );
        }
    }

    #[test]
    fn any_skips_are_reported_and_never_confirmed(
        mut rig in jittering_rig(),
        skips in prop::collection::vec(
            (any::<prop::sample::Index>(), any::<prop::sample::Index>()), 1..6),
    ) {
        let cameras = rig.cameras.len();
        for (camera, pulse) in skips {
            let camera = &mut rig.cameras[camera.index(cameras)];
            let pulse = pulse.index(camera.deviations.len());
            camera.skipped.insert(pulse);
        }
        let groups = rig.groups().len();
        let (monitor, stopped) = check_claims(&rig)?;
        let torn = (START..groups).find(|&group| rig.is_torn(group));
        if let Some(torn) = torn && torn + LONGEST_DELAY < groups {
            prop_assert!(stopped.is_some_and(|group| group <= torn + LONGEST_DELAY));
        }
        // With the audit nothing torn is ever published.
        let audit = rig.audit();
        for group in START..monitor.received_groups() as usize {
            let proof = judge_segment(group as u64..group as u64 + 1, &monitor, Some(&audit));
            prop_assert!(proof != Ok(SegmentProof::Proven) || !rig.is_torn(group));
        }
    }

    #[test]
    fn a_skip_without_delays_is_reported_one_group_later(
        rate_hz in 60.0..700.0_f64,
        cameras in 2_usize..=4,
        skip in 0_usize..40,
        noise in prop::collection::vec(0.0..1.0_f64, 4 * 60),
    ) {
        // Less jitter than the recovery that every frame of a delay must show.
        let width = 0.049 * 1e9 / rate_hz;
        let mut cameras: Vec<Camera> = noise
            .as_chunks::<60>()
.0
.iter()
            .take(cameras)
            .map(|noise| {
                Camera::steady(60).delayed(0, noise.iter().map(|position| (position * width) as i64))
            })
            .collect();
        cameras[1].skipped.insert(skip);
        let (monitor, stopped) = check_claims(&Rig::at(rate_hz, cameras))?;
        prop_assert_eq!(stopped, Some(skip + 1));
        prop_assert_eq!(monitor.fault().map(|fault| fault.first_group() as usize), Some(skip));
    }
}

#[test]
fn the_bound_leaves_room_for_the_measured_jitter() {
    let bound = |hz| PairingMonitor::jitter_bound_ns(FrameRate::from_hz(hz).unwrap());
    assert_eq!(bound(200.0), 2_465_966);
    assert!(bound(700.0) > 700_000);
}

#[test]
fn a_generator_at_the_edge_of_the_tolerance_is_followed_for_ten_minutes() {
    for slow_ppm in [-200.0, 200.0] {
        let mut rig = Rig::at(200.0, vec![Camera::steady(120_000); 2]);
        rig.slow_ppm = slow_ppm;
        let mut monitor = rig.monitor();
        for group in rig.groups() {
            assert!(monitor.observe(&group).unwrap().late.is_empty());
        }
        assert_eq!(monitor.confirmed().end, 120_000);
    }
}
