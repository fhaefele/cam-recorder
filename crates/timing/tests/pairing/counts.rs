//! Whether the counts contradict each other, compared with a list of all numbers of pulses
//! that are possible.

use std::{
    ops::Range,
    time::{Duration, Instant},
};

use cam_recorder_timing::{
    AuditDecision, BoundaryReading, CameraDeliveries, CaptureId, MissingFrames, PulseReading,
    PulseRun, QuietBoundary, WrongBoundary,
};
use proptest::prelude::*;

use crate::simulator::{Camera, Rig};

const RATE_HZ: f64 = 200.0;
const WRAP: u64 = 1 << 16;
/// More pulses than any example has.
const LIMIT: u64 = 8 * WRAP;
const OWN: CaptureId = CaptureId(1);

/// One reading of the counter.
#[derive(Clone, Debug)]
struct Reading {
    /// Pulses since the reading before it.
    pulses: u64,
    /// Time since then, in periods. The generator is at most twice as fast as applied.
    periods: u64,
    /// What the counter shows if that is not the number of pulses.
    wrong: Option<u64>,
}

fn readings(count: Range<usize>) -> impl Strategy<Value = Vec<Reading>> {
    let pulses = prop_oneof![4 => 0..300_u64, 1 => 0..70_000_u64];
    let spare = prop_oneof![4 => 0..100_u64, 1 => 0..80_000_u64];
    let wrong = prop_oneof![0..WRAP, WRAP..WRAP + 3000, Just(u64::MAX)];
    let wrong = prop::option::weighted(0.15, wrong);
    let reading = (pulses, spare, wrong).prop_map(|(pulses, spare, wrong)| Reading {
        pulses,
        periods: pulses.div_ceil(2) + spare,
        wrong,
    });
    prop::collection::vec(reading, count)
}

/// How the last group ends.
#[derive(Clone, Copy, Debug)]
enum End {
    Regular,
    Lost(u64),
    Silent,
}

/// The frames that a camera received before the baseline, and how many more or fewer
/// than pulses came after it.
fn camera() -> impl Strategy<Value = (u64, i64)> {
    let wrap = WRAP as i64;
    let difference = prop_oneof![
        6 => Just(0),
        3 => -3..=3_i64,
        1 => (-2..=2_i64).prop_map(move |wraps| wraps * wrap),
        1 => -300..300_i64,
    ];
    (0..5_u64, difference)
}

/// All that readings say about the pulses, as a list of what is possible.
struct Model {
    baseline: u64,
    /// The value that was last believed and the least number of pulses for it.
    last: (u64, u64),
    is_exact: bool,
}

impl Model {
    /// Follows a reading and returns the possible numbers of pulses at that time.
    fn read(&mut self, value: u64, periods: u64) -> Vec<u64> {
        let (last, least) = self.last;
        // Twice the rate and two pulses more.
        let possible = 2 * periods + 2;
        let fits = |total: &u64| (self.baseline + total) % WRAP == value;
        if value >= WRAP {
            self.is_exact = false;
            return (least..LIMIT).collect();
        }
        let next = (least..LIMIT).find(fits).unwrap();
        if possible >= WRAP {
            self.is_exact = false;
        } else if (value + WRAP - last) % WRAP > possible {
            self.is_exact = false;
            return (least..LIMIT).filter(fits).collect();
        }
        self.last = (value, next);
        if self.is_exact {
            vec![next]
        } else {
            (next..LIMIT).filter(fits).collect()
        }
    }
}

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
    #![proptest_config(ProptestConfig::with_cases(600))]

    #[test]
    fn counts_contradict_each_other_if_no_number_of_pulses_is_possible(
        baseline in 0..WRAP,
        readings in readings(1..6),
        cameras in prop::collection::vec(camera(), 1..4),
        groups in 1..20_usize,
        end in prop_oneof![Just(End::Regular), (1..4_u64).prop_map(End::Lost), Just(End::Silent)],
        other_cameras in any::<bool>(),
    ) {
        let rig = Rig::at(RATE_HZ, vec![Camera::steady(groups); cameras.len()]);
        let timings: Vec<_> = rig.cameras.iter().map(Camera::timing).collect();
        let before: Vec<_> = cameras.iter().map(|&(before, _)| before).collect();
        let first = boundary(baseline, &before);
        let mut now = Instant::now();
        let mut run = PulseRun::begin(OWN, rig.rate(), &timings, first, now).unwrap();
        // Readings from long before the groups say nothing about them while pulses run.
        let much_later = now + Duration::from_secs(1 << 20);
        let mut deliveries = rig.groups();
        let last = deliveries.last_mut().unwrap();
        match end {
            End::Regular => {}
            End::Lost(frames) => last[0].as_mut().unwrap().number += frames,
            End::Silent => last[0] = None,
        }
        let mut observed = vec![0; cameras.len()];
        let mut missing: Vec<MissingFrames> = vec![];
        for group in &deliveries {
            for (observed, frame) in observed.iter_mut().zip(group) {
                *observed += u64::from(frame.is_some());
            }
            if let Err(fault) = run.observe(OWN, group, much_later).unwrap().status {
                missing = fault.missing;
            }
        }

        let mut model = Model {
            baseline,
            last: (baseline, 0),
            is_exact: true,
        };
        let mut pulses = 0;
        let (stop, samples) = readings.split_last().unwrap();
        let mut value = |reading: &Reading| {
            pulses += reading.pulses;
            (pulses, reading.wrong.unwrap_or((baseline + pulses) % WRAP))
        };
        let elapsed = |reading: &Reading| Duration::from_secs_f64(reading.periods as f64 / RATE_HZ);
        for reading in samples {
            let (_, value) = value(reading);
            let possible = model.read(value, reading.periods);
            now += elapsed(reading);
            let counted = run.read_pulses(PulseReading {
                capture: OWN,
                pulse_count: value,
                began: now,
                ended: now,
            });
            prop_assert_eq!(counted.ok(), model.is_exact.then(|| possible[0]));
        }
        let (pulses, value) = value(stop);
        let (mut run, ()) = run.stop_generator(now, || ());
        now += elapsed(stop);
        let received: Vec<_> = cameras
            .iter()
            .map(|&(before, difference)| (before + pulses).saturating_add_signed(difference))
            .collect();
        prop_assert!(!run.has_contradiction());
        if other_cameras {
            // A count of one more camera comes first and changes nothing.
            let more = [&received[..], &[0]].concat();
            let refused = run.stop(Ok(boundary(value, &more)), now);
            prop_assert_eq!(refused, Err(WrongBoundary::OtherCameras {
                counted_cameras: cameras.len() + 1,
                cameras: cameras.len(),
            }));
            prop_assert!(!run.has_contradiction() && run.audit().is_none());
        }
        let possible = model.read(value, stop.periods);
        let explains = |total: u64| {
            (0..cameras.len()).all(|camera| {
                let frames = received[camera].checked_sub(before[camera]);
                let Some(frames) = frames.filter(|&frames| frames >= observed[camera]) else {
                    return false;
                };
                let range = missing.iter().find(|missing| missing.camera == camera);
                let (least, most) = range.map_or((0, Some(0)), |range| (range.at_least, range.at_most));
                total >= frames + least && most.is_none_or(|most| total <= frames + most)
            })
        };
        let decision = run.stop(Ok(boundary(value, &received)), now).unwrap();
        let agreed = matches!(decision, AuditDecision::Agreed { .. });
        prop_assert!(!agreed || model.is_exact);
        let is_possible = possible.into_iter().any(explains);
        prop_assert_eq!(run.has_contradiction(), !is_possible);
    }
}
