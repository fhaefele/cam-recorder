use cam_recorder_events::FrameTiming;
use cam_recorder_segments::{Delivery, Frame};
use cam_recorder_timing::{
    CameraCadence, CameraTiming, FrameRate, InvalidTiming, capture_deadline,
};

use crate::CapturedImage;

/// The clock with which the frame grabber stamps the end of a transfer.
pub(crate) const TRANSFER_CLOCK: &str = "sdk-dma-transfer";
pub(crate) const HOST_CLOCK: &str = "host-monotonic";

/// The regularity of the frames that a camera contributed to a segment.
///
/// The transfer times are used if every image has one, and the receive times
/// otherwise. The two clocks are never mixed. A lost frame has no transfer
/// time, so the next interval covers its period too.
pub(crate) fn frame_timing(
    frames: &[Frame<CapturedImage>],
    rate: FrameRate,
    exposure_us: f64,
) -> Result<FrameTiming, InvalidTiming> {
    // The deadline does not depend on the readout time.
    let settings = CameraTiming::new(exposure_us, exposure_us)?;
    let mut cadence = CameraCadence::new(rate, capture_deadline(rate, &[settings]));
    let has_transfers = frames
        .iter()
        .filter_map(Frame::image)
        .all(|image| image.transferred_ns.is_some());
    let mut frame_id_gaps = 0;
    let mut previous = None;
    for frame in frames {
        let id = frame.frame_id();
        if let (Some(previous), Some(id)) = (previous, id) {
            frame_id_gaps += id.saturating_sub(previous).saturating_sub(1);
        }
        previous = id;
        if let Delivery::Accepted { frame_id, image } = &frame.delivery {
            let received = frame.received_ns.0;
            let time = image.transferred_ns.filter(|_| has_transfers);
            cadence.observe(*frame_id, time.map_or(received, |time| time.0), received);
        }
    }
    let statistics = cadence.statistics();
    Ok(FrameTiming {
        configured_rate_hz: Some(statistics.configured_rate_hz),
        observed_rate_hz: statistics.observed_rate_hz,
        receive_rate_hz: statistics.receive_rate_hz,
        clock_source: match (frames.is_empty(), has_transfers) {
            (true, _) => "unspecified",
            (false, true) => TRANSFER_CLOCK,
            (false, false) => HOST_CLOCK,
        }
        .into(),
        observed_frames: frames.len() as u64,
        frame_id_gaps,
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
