//! The guarantees stated on `PairingMonitor`, on simulated camera groups that
//! use the documented bound in full.

use std::collections::BTreeSet;

use crate::simulator::{Camera, Rig};
use cam_recorder_timing::{FrameRate, PairingFaultCause, PairingMonitor};
use proptest::prelude::*;

/// A group of 2 to 4 cameras without skips. All regular deviations of a run lie
/// within a window as wide as the bound. Isolated frames are up to almost one
/// period late.
fn jittering_rig() -> impl Strategy<Value = Rig> {
    let shape = (2_usize..=4, 3_usize..60, 60.0..700.0_f64);
    shape.prop_flat_map(|(cameras, pulses, rate_hz)| {
        let rate = FrameRate::from_hz(rate_hz).unwrap();
        // Rounding of the simulated timestamps takes up to 2 ns.
        let spread = PairingMonitor::jitter_bound_ns(rate) - 2;
        let period_ns = rate.period_ns();
        let camera = (
            100.0..5000.0_f64,
            500.0..7000.0_f64,
            prop::collection::vec((0.0..=1.0_f64, 0.0..1.0_f64, any::<u8>()), pulses),
        );
        (
            // Part of the window that lies before the expected time.
            0.0..=1.0_f64,
            -190.0..190.0_f64,
            prop::collection::vec(camera, cameras),
        )
            .prop_map(move |(early, slow_ppm, cameras)| {
                let earliest = -(early * spread as f64) as i64;
                let cameras = cameras.into_iter().map(|(exposure_us, readout_us, noise)| {
                    let mut previous_late = false;
                    let deviations = noise.into_iter().map(|(position, delay, choice)| {
                        let regular = earliest + (position * spread as f64) as i64;
                        previous_late = !previous_late && choice < 40;
                        if previous_late {
                            // The next frame may be as early as the window allows
                            // and still has to arrive later than this one.
                            let latest = (period_ns as f64 * 0.999) as i64 + earliest - 1;
                            regular.max((delay * latest as f64) as i64)
                        } else {
                            regular
                        }
                    });
                    Camera {
                        exposure_us,
                        readout_us,
                        skipped: BTreeSet::new(),
                        deviations: deviations.collect(),
                    }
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
    let true_group = |group: usize| (0..rig.cameras.len()).all(|c| rig.frame_is_true(c, group));
    for (index, group) in rig.groups().iter().enumerate() {
        let result = monitor.observe(group);
        let confirmed = monitor.confirmed_groups() as usize;
        prop_assert!((0..confirmed).all(true_group), "confirmed {confirmed}");
        match result {
            Ok(status) => {
                prop_assert_eq!(status.confirmed_groups as usize, confirmed);
                // One later group is always enough.
                prop_assert!(confirmed >= index, "group {index} confirmed {confirmed}");
                prop_assert_eq!(confirmed > index, index > 0 && status.late.is_empty());
            }
            Err(fault) => {
                prop_assert_eq!(fault.first_group() as usize, confirmed);
                for evidence in &fault.groups {
                    for (camera, frame) in evidence.frames.iter().enumerate() {
                        let correct = rig.frame_is_true(camera, evidence.group as usize);
                        prop_assert!(correct || !frame.on_time);
                    }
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
    fn jitter_within_the_bound_is_never_reported(rig in jittering_rig()) {
        let (_, stopped) = check_claims(&rig)?;
        prop_assert_eq!(stopped, None);
    }

    #[test]
    fn a_single_skip_is_reported_one_group_later_at_the_latest(
        mut rig in jittering_rig(),
        camera in any::<prop::sample::Index>(),
        pulse in any::<prop::sample::Index>(),
    ) {
        let camera = camera.index(rig.cameras.len());
        let pulse = pulse.index(rig.cameras[camera].deviations.len());
        rig.cameras[camera].skipped.insert(pulse);
        let groups = rig.groups().len();
        let (monitor, stopped) = check_claims(&rig)?;
        prop_assert!(monitor.confirmed_groups() as usize <= pulse);
        if pulse + 1 < groups {
            prop_assert!(stopped.is_some_and(|group| group <= pulse + 1));
            let fault = monitor.fault().unwrap();
            // An isolated delay right before the skip belongs to the same doubt.
            prop_assert!(fault.first_group() as usize + 1 >= pulse);
            prop_assert_eq!(
                &fault.cause,
                &PairingFaultCause::DifferentFrameTriggers { cameras: vec![camera] }
            );
        }
    }

    #[test]
    fn any_skips_after_the_second_group_are_reported(
        mut rig in jittering_rig(),
        skips in prop::collection::vec(
            (any::<prop::sample::Index>(), any::<prop::sample::Index>()), 1..6),
    ) {
        let cameras = rig.cameras.len();
        let mut first = usize::MAX;
        for (camera, pulse) in skips {
            let camera = &mut rig.cameras[camera.index(cameras)];
            let pulse = 2 + pulse.index(camera.deviations.len() - 2);
            camera.skipped.insert(pulse);
            first = first.min(pulse);
        }
        let groups = rig.groups().len();
        let (_, stopped) = check_claims(&rig)?;
        if first + 1 < groups {
            prop_assert!(stopped.is_some_and(|group| group <= first + 1));
        }
    }
}

#[test]
fn the_bound_leaves_room_for_the_measured_jitter() {
    let bound = |hz| PairingMonitor::jitter_bound_ns(FrameRate::from_hz(hz).unwrap());
    assert_eq!(bound(200.0), 2_495_996);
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
        assert_eq!(monitor.confirmed_groups(), 120_000);
    }
}
