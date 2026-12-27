use cam_recorder_events::FrameTiming;
use cam_recorder_segments::Frame;
use cam_recorder_timing::{
    CameraCadence, CameraTiming, FrameRate, InvalidTiming, capture_deadline,
};

use crate::{CapturedImage, content::transferred_ns};

/// The clock with which the frame grabber stamps the end of a transfer.
pub(crate) const TRANSFER_CLOCK: &str = "sdk-dma-transfer";

/// The regularity of the frames that a camera contributed to a segment.
pub(crate) fn frame_timing(
    frames: &[Frame<CapturedImage>],
    rate: FrameRate,
    exposure_us: f64,
) -> Result<FrameTiming, InvalidTiming> {
    // The deadline only decides which intervals count as a stall. The readout
    // time is not known here, and a few milliseconds do not matter for that.
    let settings = CameraTiming::new(exposure_us, exposure_us)?;
    let mut cadence = CameraCadence::new(rate, capture_deadline(rate, &[settings]));
    for frame in frames {
        cadence.observe(frame.frame_id, frame.timestamp_ns, frame.received_ns);
    }
    let statistics = cadence.statistics();
    let is_timed = frames.iter().any(|frame| transferred_ns(frame).is_some());
    Ok(FrameTiming {
        configured_rate_hz: Some(statistics.configured_rate_hz),
        observed_rate_hz: statistics.observed_rate_hz,
        receive_rate_hz: statistics.receive_rate_hz,
        clock_source: if is_timed {
            TRANSFER_CLOCK
        } else {
            "unspecified"
        }
        .into(),
        observed_frames: statistics.observed_frames,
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
