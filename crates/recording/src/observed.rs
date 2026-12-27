//! When the frames of a camera arrived.

use crate::{container::Unreadable, loader::Loader};

const NANOSECONDS_HZ: f64 = 1_000_000_000.0;

/// A frame that the recorder waited for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ObservedFrame {
    /// Its place among the stored images, or `None` if it was lost.
    pub image: Option<u64>,
    /// The number that identifies the frame, if there is one.
    pub frame_id: Option<u64>,
    /// The device timestamp in nanoseconds. `None` if there is none, or if it
    /// comes from another clock or has another unit.
    pub device_timestamp_ns: Option<u64>,
}

pub(crate) fn read(
    loader: &mut Loader,
    group: &str,
    clock: &str,
) -> Result<Vec<ObservedFrame>, Unreadable> {
    let statuses = loader.dictionary(group, "status")?;
    let ids = loader.unsigned(group, "frame_id")?;
    let has_id = loader.booleans(group, "frame_id_available")?;
    let times = loader.unsigned(group, "device_timestamp_ns")?;
    let has_time = loader.booleans(group, "device_timestamp_available")?;
    let ticks = loader.unsigned(group, "raw_ticks")?;
    let has_ticks = loader.booleans(group, "raw_ticks_available")?;
    let clocks = loader.dictionary(group, "device_clock_source")?;
    let clocks: Vec<_> = clocks.iter().collect();
    let frequencies = loader.floats(group, "tick_frequency_hz")?;
    let rows = statuses.len();
    if [
        ids.len(),
        has_id.len(),
        times.len(),
        has_time.len(),
        ticks.len(),
        has_ticks.len(),
        clocks.len(),
        frequencies.len(),
    ]
    .iter()
    .any(|&count| count != rows)
    {
        return Err("the observation columns have different lengths".into());
    }
    let is_comparable =
        |row: usize| has_time[row] && clocks[row] == clock && frequencies[row] == NANOSECONDS_HZ;
    // Both are the same reading of the clock, so one of them was damaged.
    if (0..rows).any(|row| is_comparable(row) && has_ticks[row] && ticks[row] != times[row]) {
        return Err("the device timestamps contradict their own ticks".into());
    }
    let mut images = 0..;
    Ok(statuses
        .iter()
        .enumerate()
        .map(|(row, status)| ObservedFrame {
            image: if status == "accepted" {
                images.next()
            } else {
                None
            },
            frame_id: has_id[row].then_some(ids[row]),
            device_timestamp_ns: is_comparable(row).then_some(times[row]),
        })
        .collect())
}
