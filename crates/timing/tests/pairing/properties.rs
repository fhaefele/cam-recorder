//! The guarantees stated on `PairingMonitor`, on simulated camera groups that
//! use the documented bounds in full.

use std::collections::BTreeSet;

use cam_recorder_timing::{
    FrameRate, PairingFaultCause, PairingMonitor, SegmentProof, judge_segment,
};
use proptest::prelude::*;

use crate::simulator::{Camera, Rig};

/// Largest value of `longest_delay` at any rate.
const MOST_LATE: usize = 16;

fn longest_delay(rate: FrameRate) -> usize {
    PairingMonitor::longest_delay(rate) as usize
}

fn settling_groups(rate: FrameRate) -> usize {
    PairingMonitor::settling_groups(rate) as usize
}

/// Rates with every number of settling groups, slow ones as often as fast ones.
fn rates() -> impl Strategy<Value = f64> {
    prop_oneof![1.0..50.0_f64, 50.0..200.0_f64, 200.0..700.0_f64]
}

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

fn stretch(longest_delay: usize) -> impl Strategy<Value = Stretch> {
    let steps = prop::collection::vec(0.0..1.0_f64, 0..longest_delay);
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
    let mut deviations = Vec::with_capacity(pulses + MOST_LATE);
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
    let shape = (2_usize..=4, 1_usize..73, rates());
    shape.prop_flat_map(|(cameras, recorded, rate_hz)| {
        let rate = FrameRate::from_hz(rate_hz).unwrap();
        let pulses = settling_groups(rate) + recorded;
        // Rounding of the simulated timestamps takes up to 2 ns.
        let spread = (PairingMonitor::jitter_bound_ns(rate) - 2) as f64;
        let period = rate.period_ns() as f64;
        let camera = (
            100.0..5000.0_f64,
            500.0..7000.0_f64,
            prop::collection::vec(stretch(longest_delay(rate)), pulses),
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
    let start = settling_groups(rig.rate());
    let longest_delay = longest_delay(rig.rate());
    let mut resolved = start;
    for (index, group) in rig.groups().iter().enumerate() {
        let result = monitor.observe(group);
        let confirmed = monitor.confirmed();
        prop_assert_eq!(confirmed.start as usize, start);
        let end = confirmed.end as usize;
        for group in resolved..end {
            prop_assert!(!rig.is_torn(group), "confirmed torn group {}", group);
        }
        prop_assert!(end >= resolved);
        resolved = end;
        match result {
            Ok(status) => {
                prop_assert_eq!(&status.confirmed, &confirmed);
                prop_assert!(index < end + longest_delay);
                if index >= start {
                    prop_assert_eq!(end > index, status.late.is_empty());
                }
            }
            Err(fault) => {
                prop_assert!(fault.first_group() as usize >= end || confirmed.is_empty());
                prop_assert!(fault.groups.len() <= longest_delay + 1);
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
        let start = settling_groups(rig.rate());
        let longest_delay = longest_delay(rig.rate());
        let (monitor, stopped) = check_claims(&rig)?;
        prop_assert!(monitor.confirmed().end as usize <= pulse.max(start));
        let latest = pulse.max(start) + longest_delay;
        if latest < groups {
            prop_assert!(stopped.is_some_and(|group| group <= latest));
        }
        if let Some(fault) = monitor.fault() {
            prop_assert!(fault.first_group() as usize <= pulse.max(start));
            prop_assert!(fault.first_group() as usize + longest_delay >= pulse);
            // If all others are late as well, they may have skipped the pulse too.
            let late = |camera: usize| {
                let lag_ns = fault.groups.last().and_then(|group| group.frames[camera].lag_ns);
                lag_ns.is_some_and(|lag_ns| 2 * lag_ns >= rig.rate().period_ns())
            };
            if !(0..rig.cameras.len()).all(late) {
                prop_assert_eq!(
                    &fault.cause,
                    &PairingFaultCause::DifferentFrameTriggers { cameras: vec![camera] }
                );
            }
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
        let start = settling_groups(rig.rate());
        let longest_delay = longest_delay(rig.rate());
        let (monitor, stopped) = check_claims(&rig)?;
        let torn = (start..groups).find(|&group| rig.is_torn(group));
        if let Some(torn) = torn && torn + longest_delay < groups {
            prop_assert!(stopped.is_some_and(|group| group <= torn + longest_delay));
        }
        // With the audit nothing torn is ever published.
        let audit = rig.audit();
        for group in start..monitor.received_groups() as usize {
            let proof = judge_segment(group as u64..group as u64 + 1, &monitor, Some(&audit));
            prop_assert!(proof != Ok(SegmentProof::Proven) || !rig.is_torn(group));
        }
    }

    /// The hardest start: every camera may begin with a delay of any tolerated
    /// length, and up to two pulses are skipped before or shortly after it ends.
    #[test]
    fn a_delayed_start_is_tolerated_and_hides_no_skip_at_any_rate(
        rate_hz in rates(),
        delays in prop::collection::vec(
            (prop_oneof![Just(1.0), 0.0..=1.0_f64], 0.051..0.5_f64, 0.0..0.95_f64), 2..=4),
        skips in prop::collection::vec(
            (any::<prop::sample::Index>(), any::<prop::sample::Index>()), 0..=2),
    ) {
        let rate = FrameRate::from_hz(rate_hz).unwrap();
        let period = rate.period_ns() as f64;
        let start = settling_groups(rate);
        let longest_delay = longest_delay(rate);
        let pulses = start + 2 * longest_delay + 4;
        let mut cameras: Vec<Camera> = delays
            .into_iter()
            .map(|(length, step, last)| {
                let frames = (length * longest_delay as f64).round() as usize;
                let delay = (0..frames).rev().map(|n| ((last + n as f64 * step) * period) as i64);
                Camera::steady(pulses).delayed(0, delay)
            })
            .collect();
        let count = cameras.len();
        for (camera, pulse) in &skips {
            cameras[camera.index(count)].skipped.insert(pulse.index(start + 2));
        }
        let rig = Rig::at(rate_hz, cameras);
        let (_, stopped) = check_claims(&rig)?;
        // Cameras that skip equally many pulses while settling belong together
        // again afterwards. Only the audit sees that.
        let torn = (start..rig.groups().len()).any(|group| rig.is_torn(group));
        prop_assert!(!torn || stopped.is_some());
        prop_assert!(!skips.is_empty() || stopped.is_none());
    }

    /// The first frames may be delayed in any way, even without coming closer,
    /// as long as that ends in time. It may be reported as a fault, but it never
    /// makes a wrong group look right.
    #[test]
    fn one_skip_never_confirms_a_wrong_group_whatever_the_first_delays(
        rate_hz in rates(),
        delays in prop::collection::vec(
            (
                prop_oneof![Just(1.0), 0.0..=1.0_f64],
                // Cameras that all stay near one level hide a skip best.
                0.0..0.95_f64,
                prop::collection::vec(0.0..=1.0_f64, MOST_LATE),
            ),
            2..=4),
        camera in any::<prop::sample::Index>(),
        pulse in any::<prop::sample::Index>(),
    ) {
        let rate = FrameRate::from_hz(rate_hz).unwrap();
        let period = rate.period_ns() as f64;
        let start = settling_groups(rate);
        let longest_delay = longest_delay(rate);
        let pulse = pulse.index(start + 3);
        let mut cameras: Vec<Camera> = delays
            .into_iter()
            .map(|(length, least, above)| {
                let frames = (length * longest_delay as f64).round() as usize;
                let delay = above
                    .into_iter()
                    .take(frames)
                    .map(|above| ((least + above * (0.95 - least)) * period) as i64);
                Camera::steady(pulse + start + longest_delay).delayed(0, delay)
            })
            .collect();
        let camera = camera.index(cameras.len());
        cameras[camera].skipped.insert(pulse);
        let (monitor, stopped) = check_claims(&Rig::at(rate_hz, cameras))?;
        prop_assert!(monitor.confirmed().end as usize <= pulse.max(start));
        prop_assert!(stopped.is_some());
    }

    /// Every regular frame is as early or as late as allowed, which moves the
    /// expected time as far as possible.
    #[test]
    fn skips_with_deviations_at_the_ends_of_the_bound_are_never_confirmed(
        rate_hz in rates(),
        slow_ppm in prop_oneof![Just(-199.0), Just(199.0)],
        early in prop_oneof![Just(0.0), Just(0.5), Just(1.0)],
        cameras in prop::collection::vec(
            (
                // Late frames until here, early ones afterwards.
                any::<prop::sample::Index>(),
                0_usize..3,
                0_usize..2,
                any::<bool>(),
                prop_oneof![Just(0.0), Just(0.17), Just(0.42), Just(0.501)],
            ),
            2..=3),
    ) {
        let rate = FrameRate::from_hz(rate_hz).unwrap();
        let (start, longest_delay) = (settling_groups(rate), longest_delay(rate));
        let period = rate.period_ns();
        let spread = PairingMonitor::jitter_bound_ns(rate) - 4;
        let earliest = -((early * spread as f64) as i64);
        // The least by which a delay shrinks, also with a generator that is off.
        let step = period / 20 + 2 * (period / 5000 + 1) + 3;
        let pulses = 4 * start + 4;
        let cameras = cameras.into_iter().map(|(switch, on_time, gap, two_delays, last)| {
            let switch = switch.index(start + 2);
            let skip = on_time + longest_delay + gap;
            let last = earliest + (last * period as f64) as i64;
            let delay = (0..longest_delay as i64).rev().map(|n| last + n * step);
            let regular = (0..pulses)
                .map(|pulse| if pulse < switch { earliest + spread } else { earliest });
            let camera = Camera::steady(pulses)
                .delayed(0, regular)
                .delayed(on_time, delay.clone())
                .skipping(&[skip]);
            if two_delays { camera.delayed(skip + 1, delay) } else { camera }
        });
        let mut rig = Rig::at(rate_hz, cameras.collect());
        rig.slow_ppm = slow_ppm;
        let (_, stopped) = check_claims(&rig)?;
        let torn = (start..rig.groups().len()).any(|group| rig.is_torn(group));
        prop_assert!(!torn || stopped.is_some());
    }

    #[test]
    fn a_skip_refutes_no_group_before_it(
        rate_hz in rates(),
        cameras in 2_usize..=4,
        everyone in any::<bool>(),
        recorded in 1_usize..30,
        noise in prop::collection::vec(0.0..1.0_f64, 4 * 90),
    ) {
        let width = 0.15 * 1e9 / rate_hz;
        let start = settling_groups(FrameRate::from_hz(rate_hz).unwrap());
        let skip = start + recorded;
        let cameras = noise.chunks(90).take(cameras).enumerate().map(|(camera, noise)| {
            let noise = noise.iter().map(|position| (position * width) as i64);
            let skips: &[usize] = if everyone || camera == 1 { &[skip] } else { &[] };
            Camera::steady(90).delayed(0, noise).skipping(skips)
        });
        let rig = Rig::at(rate_hz, cameras.collect());
        let (monitor, stopped) = check_claims(&rig)?;
        prop_assert!(stopped.is_some());
        let segment = start as u64..skip as u64;
        let audit = rig.audit();
        for audit in [None, Some(&audit)] {
            let proof = judge_segment(segment.clone(), &monitor, audit);
            prop_assert_eq!(proof, Ok(SegmentProof::Proven));
        }
    }

    #[test]
    fn a_skip_without_delays_is_reported_one_group_later(
        rate_hz in rates(),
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
    assert_eq!(bound(200.0), 2_432_866);
    assert_eq!(bound(50.0), 9_923_962);
    assert_eq!(bound(700.0), 695_056);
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
