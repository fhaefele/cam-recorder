//! Numbers that no working hardware delivers. They must neither end the process nor
//! turn into proof.

use std::time::{Duration, Instant};

use cam_recorder_timing::{
    BoundaryReading, CameraCadence, CameraDeliveries, CameraTiming, CaptureId, Delivery, FrameRate,
    InvalidSegment, PulseReading, PulseRun, QuietBoundary, capture_deadline,
};
use proptest::prelude::*;

use crate::simulator::{Camera, Rig};

fn number() -> impl Strategy<Value = u64> {
    prop_oneof![
        4 => 0..5_u64,
        1 => u64::MAX - 5..=u64::MAX,
        1 => (0..64_u32).prop_map(|bit| 1 << bit),
        1 => any::<u64>(),
    ]
}

const CAPTURE: CaptureId = CaptureId(3);

fn boundary(pulse_count: u64, received: [u64; 2]) -> QuietBoundary {
    let cameras = received.map(|received| CameraDeliveries {
        received,
        queued: 0,
    });
    let reading = BoundaryReading {
        capture: CAPTURE,
        pulse_count,
        cameras: cameras.to_vec(),
    };
    QuietBoundary::settled(&reading, reading.clone()).unwrap()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    #[test]
    fn no_sequence_of_numbers_ends_the_process(
        rate_hz in prop_oneof![Just(1e6), Just(200.0), Just(1.0 / 3600.0)],
        frames in prop::collection::vec(prop::array::uniform2((number(), number())), 1..30),
        readings in prop::collection::vec((number(), number(), number()), 1..30),
        baseline in (number(), [number(), number()]),
        end in (number(), [number(), number()]),
    ) {
        let rate = FrameRate::from_hz(rate_hz).unwrap();
        let cameras = [
            CameraTiming::new(1e-9, 1e-9).unwrap(),
            CameraTiming::new(3.6e9, 3.6e9).unwrap(),
        ];
        let deadline = capture_deadline(rate, &cameras);
        let now = Instant::now();
        let time = |seconds| now.checked_add(Duration::from_secs(seconds)).unwrap_or(now);
        let mut readings = readings.into_iter();
        let baseline = boundary(baseline.0, baseline.1);
        let mut run = PulseRun::begin(CAPTURE, rate, &cameras, baseline, now).unwrap();
        let mut cadence = CameraCadence::new(rate, deadline);
        let mut groups = Vec::new();
        for group in frames {
            let received = run.observe(CAPTURE, &group.map(|(number, ns)| Some(Delivery {
                number,
                timestamp_ns: Some(ns),
            })), time(group[1].0));
            groups.push(received.unwrap().group);
            if let Some((pulse_count, began, ended)) = readings.next() {
                let (began, ended) = (time(began), time(ended));
                let _ = run.read_pulses(PulseReading { capture: CAPTURE, pulse_count, began, ended });
            }
            cadence.observe(group[0].0, Some(group[0].1), group[1].1);
            let _ = cadence.statistics();
        }
        let (mut run, ()) = run.stop_generator(now, || ());
        run.stop(Ok(boundary(end.0, end.1)), now).unwrap();
        for group in &groups {
            let _ = run.judge(group);
        }
    }
}

#[test]
fn a_loss_beyond_the_range_of_a_counter_stays_a_loss() {
    // Camera 1 is late by three periods and then reports the largest number.
    let rig = Rig::at(200.0, vec![Camera::steady(3); 2]);
    let mut groups = rig.groups();
    let late = |group: usize| groups[group][1].unwrap().timestamp_ns.unwrap() + 15_000_000;
    let (second, third) = (late(1), late(2));
    groups[1][1].as_mut().unwrap().timestamp_ns = Some(second);
    let last = groups[2][1].as_mut().unwrap();
    (last.number, last.timestamp_ns) = (u64::MAX, Some(third));
    let mut run = rig.begin();
    run.observe(&groups[0]).unwrap();
    run.observe(&groups[1]).unwrap();
    let fault = run.observe(&groups[2]).unwrap_err();
    let missing = fault.missing.iter().find(|missing| missing.camera == 1);
    let missing = missing.unwrap();
    assert_eq!(missing.at_least, u64::MAX - 3);
    assert!(missing.at_most.is_none_or(|most| most >= missing.at_least));
    rig.stop(&mut run);
    assert!(run.has_contradiction());
    assert_eq!(run.judge(0..3), Err(InvalidSegment::Settling));
}
