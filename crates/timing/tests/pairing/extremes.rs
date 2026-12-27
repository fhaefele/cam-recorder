//! Numbers that no working hardware delivers. They must neither end the process nor
//! turn into proof.

use cam_recorder_events::{DeviceNanos, HostNanos};
use cam_recorder_timing::{
    BoundaryReading, CameraCadence, CameraDeliveries, CameraTiming, CaptureId, Delivery, FrameRate,
    PulseReading, PulseRun, QuietBoundary, capture_deadline,
};
use proptest::prelude::*;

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
        let now = HostNanos(1_000_000_000);
        let time = HostNanos;
        let mut readings = readings.into_iter();
        let baseline = boundary(baseline.0, baseline.1);
        let mut run = PulseRun::begin(CAPTURE, rate, &cameras, baseline, now).unwrap();
        let mut cadence = CameraCadence::new(rate, deadline);
        let mut groups = Vec::new();
        for group in frames {
            let received = run.observe(CAPTURE, &group.map(|(number, ns)| Some(Delivery {
                number,
                timestamp_ns: Some(DeviceNanos(ns)),
            })), time(group[1].0));
            let (name, _fault, _contradiction) = received.unwrap().into_parts();
            groups.push(name);
            if let Some((pulse_count, began, ended)) = readings.next() {
                let (began, ended) = (time(began), time(ended));
                let _ = run.read_pulses(PulseReading { capture: CAPTURE, pulse_count, began, ended });
            }
            cadence.observe(group[0].0, Some(DeviceNanos(group[0].1)), time(group[1].1));
            let _ = cadence.statistics();
        }
        let (mut run, ()) = run.stop_generator(now, || ());
        let _ = run.stop(Ok(boundary(end.0, end.1)), now).unwrap();
        for group in &groups {
            let _ = run.judge(group);
        }
    }
}
