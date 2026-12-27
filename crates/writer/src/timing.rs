use cam_recorder_events::{DeviceNanos, FrameTiming, HostNanos};
use cam_recorder_timing::{
    CameraCadence, CameraTiming, FrameRate, InvalidTiming, capture_deadline,
};

use crate::content::Observation;

/// The clock with which the frame grabber stamps the end of a transfer.
pub(crate) const TRANSFER_CLOCK: &str = "sdk-dma-transfer";

/// The regularity of the frames that a camera contributed to a segment.
pub(crate) fn frame_timing(
    frames: &[Observation],
    rate: FrameRate,
    exposure_us: f64,
) -> Result<FrameTiming, InvalidTiming> {
    // The deadline only decides which intervals count as a stall. The readout
    // time is not known here, and a few milliseconds do not matter for that.
    let settings = CameraTiming::new(exposure_us, exposure_us)?;
    let mut cadence = CameraCadence::new(rate, capture_deadline(rate, &[settings]));
    let mut is_interrupted = false;
    for frame in frames {
        let Some(id) = frame.id else {
            is_interrupted = true;
            continue;
        };
        // Nothing tells how many periods passed since the last known number. Such
        // a frame is usually the last one, and then the statistics before it stay.
        if std::mem::take(&mut is_interrupted) {
            cadence.restart();
        }
        let transferred = frame.transferred_ns.map(DeviceNanos);
        let received = HostNanos(frame.received_ns.unwrap_or(0));
        cadence.observe(id, transferred, received);
    }
    let statistics = cadence.statistics();
    let is_timed = frames.iter().any(|frame| frame.transferred_ns.is_some());
    // An unknown time would count as an interval of any length.
    let has_receive_times = frames.iter().all(|frame| frame.received_ns.is_some());
    Ok(FrameTiming {
        configured_rate_hz: Some(statistics.configured_rate_hz),
        observed_rate_hz: statistics.observed_rate_hz,
        receive_rate_hz: statistics.receive_rate_hz.filter(|_| has_receive_times),
        clock_source: if is_timed {
            TRANSFER_CLOCK
        } else {
            "unspecified"
        }
        .into(),
        observed_frames: frames.len() as u64,
        frame_id_gaps: statistics.frame_id_gaps,
        nonmonotonic_timestamps: statistics.nonmonotonic_timestamps,
        longest_interval_ns: statistics.longest_interval_ns,
        drift_ns: statistics.drift_ns,
        segment_rate_hz: statistics.segment_rate_hz,
        interval_stddev_ns: Some(statistics.interval_stddev_ns),
        stall_count: statistics.stall_count,
        drift_ppm: Some(statistics.drift_ppm),
        sustained_drift: statistics.sustained_drift,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_ids_are_no_gaps() {
        for ids in [
            [None, None, Some(12), Some(13)],
            [Some(7), None, None, Some(14)],
            [Some(7), None, Some(11), None],
            [None; 4],
        ] {
            let frames = ids.map(|id| Observation {
                id,
                transferred_ns: None,
                received_ns: None,
            });
            let rate = FrameRate::from_hz(125.0).unwrap();
            let timing = frame_timing(&frames, rate, 1500.0).unwrap();
            assert_eq!(
                (timing.observed_frames, timing.frame_id_gaps),
                (4, 0),
                "{ids:?}"
            );
            assert_eq!(timing.receive_rate_hz, None);
        }
    }

    #[test]
    fn missing_receive_times_are_filled_in_order() {
        for (times, expected) in [
            ([None, None, Some(12), Some(13)], [10, 11, 12, 13]),
            ([Some(7), None, None, Some(10)], [7, 8, 9, 10]),
            ([Some(7), None, Some(11), None], [7, 8, 11, 12]),
            ([None; 4], [0, 1, 2, 3]),
            ([None, None, Some(1), None], [0, 1, 1, 2]),
        ] {
            assert!(
                crate::content::fill_unknown(times.into_iter()).eq(expected),
                "{times:?}"
            );
        }
    }

    #[test]
    fn an_unknown_number_breaks_the_sequence_even_with_a_transfer_time() {
        let frames = [
            (Some(7), 1),
            (Some(9), 21),
            (None, 32),
            (Some(15), 62),
            (Some(18), 89),
        ]
        .map(|(id, ms)| Observation {
            id,
            transferred_ns: Some(ms * 1_000_000),
            received_ns: None,
        });
        let rate = FrameRate::from_hz(125.0).unwrap();
        let timing = frame_timing(&frames, rate, 1500.0).unwrap();
        assert_eq!(timing.observed_frames, 5);
        // One gap before the unknown number and two after it.
        assert_eq!(timing.frame_id_gaps, 3);
        // Only 15 to 18 counts for drift, 27 ms for three periods of 8 ms.
        assert_eq!(timing.drift_ns, 3_000_000);
        assert_eq!(timing.drift_ppm, Some(125_000.0));

        let end = frame_timing(&frames[..3], rate, 1500.0).unwrap();
        assert_eq!(end.frame_id_gaps, 1);
        // 20 ms for the two periods from 7 to 9.
        assert_eq!(end.drift_ns, 4_000_000);
        assert_eq!(end.segment_rate_hz, Some(50.0));
    }

    /// The verifier uses these values too, so it cannot notice if two of them are
    /// exchanged. Every one is different here.
    #[test]
    fn every_statistic_stands_under_its_own_name() {
        // The clock goes back three times. After that there is one long pause, and
        // later two frames are lost.
        let intervals = [500, 20].into_iter().chain([10; 63]);
        let transfers = intervals.scan(1000, |time, interval| {
            *time += interval;
            Some(*time)
        });
        let transfers = [9000, 8000, 7000, 1000].into_iter().chain(transfers);
        let frames: Vec<_> = (0..)
            .zip(transfers)
            .map(|(place, transferred)| Observation {
                id: Some(if place < 40 { place } else { place + 2 }),
                transferred_ns: Some(transferred * 1_000_000),
                received_ns: Some(1_000_000 + place * 12_000_000),
            })
            .collect();
        let rate = FrameRate::from_hz(125.0).unwrap();
        let timing = frame_timing(&frames, rate, 1500.0).unwrap();
        let near = |value: Option<f64>, expected: f64| {
            let value = value.unwrap();
            assert!((value / expected - 1.0).abs() < 1e-9, "{value}, {expected}");
        };
        near(timing.configured_rate_hz, 125.0);
        near(timing.receive_rate_hz, 1000.0 / 12.0);
        near(timing.segment_rate_hz, 65.0 / 1.15);
        near(timing.interval_stddev_ns, 60_301_020.039_063);
        near(timing.drift_ppm, 614e6 / 536.0);
        // The last 64 transfers.
        near(timing.observed_rate_hz, 100.0);
        assert_eq!(timing.clock_source, "sdk-dma-transfer");
        assert_eq!(timing.observed_frames, 69);
        assert_eq!(timing.frame_id_gaps, 2);
        assert_eq!(timing.nonmonotonic_timestamps, 3);
        assert_eq!(timing.stall_count, 1);
        assert_eq!(timing.longest_interval_ns, 500_000_000);
        assert_eq!(timing.drift_ns, 614_000_000);
        assert!(timing.sustained_drift);
    }
}
