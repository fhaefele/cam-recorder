//! What the counts at the stop say about pulses and frames, with readings that come after any
//! pause or cannot be true.

use cam_recorder_events::HostNanos;
use cam_recorder_timing::{
    AuditDecision, BoundaryReading, CameraDeliveries, CaptureId, PulseReading, PulseRun,
    QuietBoundary,
};
use proptest::prelude::*;

use crate::simulator::{Camera, Rig};

const RATE_HZ: f64 = 200.0;
const WRAP: u64 = 1 << 16;
const OWN: CaptureId = CaptureId(1);

fn boundary(pulse_count: u64, received: &[u64]) -> QuietBoundary {
    let cameras = received.iter().map(|&received| CameraDeliveries {
        received,
        queued: 0,
    });
    let reading = BoundaryReading {
        capture: OWN,
        pulse_count,
        cameras: cameras.collect(),
    };
    QuietBoundary::settled(&reading, reading.clone()).unwrap()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    #[test]
    fn counts_agree_only_if_every_pulse_has_its_frames(
        baseline in 0..WRAP,
        // Pulses since the reading before, how many quarters of a period more it took, and
        // whether this one shows a wrong value.
        readings in prop::collection::vec(
            (prop_oneof![4 => 0..300_u64, 1 => 0..140_000_u64, 1 => 32_764..32_768_u64],
                0..4_u64, prop::bool::weighted(0.1)), 1..6),
        before in prop::collection::vec(0..5_u64, 1..4),
        missing in prop::collection::vec(prop_oneof![3 => Just(0), 1 => 0..3_u64], 3),
    ) {
        let rig = Rig::at(RATE_HZ, vec![Camera::steady(1); before.len()]);
        let timings: Vec<_> = rig.cameras.iter().map(Camera::timing).collect();
        let mut now = HostNanos(1_000_000_000);
        let first = boundary(baseline, &before);
        let mut run = PulseRun::begin(OWN, rig.rate(), &timings, first, now).unwrap();
        let (last, samples) = readings.split_last().unwrap();
        let time = |quarters: u64| (quarters as f64 * 1e9 / RATE_HZ / 4.0) as u64;
        // The counter may have wrapped if twice the rate and nearly two pulses more reach its
        // range. The time since the last value that can be true decides, whatever is read then.
        let is_short = |quarters: u64| quarters <= 4 * (WRAP / 2 - 2);
        let (mut pulses, mut pause, mut is_known) = (0, 0, true);
        let mut was_wrong = false;
        for &(more, quarters, is_wrong) in samples {
            pulses += more;
            pause += 4 * more + quarters;
            now.0 += time(4 * more + quarters);
            // After two wrong values in a row the counter may have started again.
            is_known &= is_short(pause) && !(was_wrong && is_wrong);
            was_wrong = is_wrong;
            let shown = (baseline + pulses) % WRAP;
            let counted = run.read_pulses(PulseReading {
                capture: OWN,
                pulse_count: if is_wrong { shown + WRAP } else { shown },
                began: now,
                ended: now,
            });
            let counted = counted.ok().map(|counted| {
                let (pulses, contradiction) = counted.into_parts();
                assert_eq!(contradiction, None);
                pulses
            });
            prop_assert_eq!(run.is_counter_lost(), !is_known);
            prop_assert_eq!(counted, (is_known && !is_wrong).then_some(pulses));
            if !is_wrong {
                pause = 0;
            }
        }
        pulses += last.0;
        now.0 += time(4 * last.0 + last.1);
        is_known &= is_short(pause + 4 * last.0 + last.1);
        let (mut run, ()) = run.stop_generator(now, || ());
        let frames = before.iter().zip(&missing);
        let received: Vec<_> =
            frames.map(|(before, missing)| (before + pulses).saturating_sub(*missing)).collect();
        let fewer: Vec<_> = received.iter().zip(&before).map(|(end, before)| end.checked_sub(*before)).collect();
        let end = boundary((baseline + pulses) % WRAP, &received);
        let (audit, contradiction) = run.stop(Ok(end), now).unwrap().into_parts();
        prop_assert_eq!(run.contradiction(), contradiction.as_ref());
        let agreed = matches!(audit, AuditDecision::Agreed { .. });
        let is_complete = fewer.iter().all(|&frames| frames == Some(pulses));
        prop_assert!(!agreed || is_complete);
        prop_assert!(!is_known || pulses == 0 || agreed == is_complete);
        // Right counts are never doubted, and frames of a single camera never disappear.
        prop_assert!(!(is_complete && contradiction.is_some()));
        let differ = fewer.iter().any(|frames| *frames != fewer[0]);
        prop_assert!(!(differ || is_known && !is_complete) || contradiction.is_some());
    }
}
