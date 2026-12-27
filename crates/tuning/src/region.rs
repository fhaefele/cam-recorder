//! Readout regions: steps, the edges of the sensor, turned images and smaller regions.
//!
//! All coordinates count pixels of the image that a camera sends if it reads the whole
//! sensor. A reversed image has reversed coordinates already, because the camera moves
//! the region with it.

use cam_recorder_model::{CameraName, Orientation, ReadoutRegion};

use crate::{
    field::{CameraField, Field},
    limits::{CameraRanges, FieldError, Problem, SettingRange},
};

/// The errors of a region that the camera cannot read, one for each wrong number.
pub(crate) fn check(
    camera: CameraName,
    [x, y, width, height]: [i64; 4],
    ranges: &CameraRanges,
) -> Vec<FieldError> {
    let field = Field::Camera(camera, CameraField::ReadoutRegion);
    let mut errors = Vec::new();
    for (part, value, range) in [
        ("x", x, ranges.offset_x),
        ("y", y, ranges.offset_y),
        ("width", width, ranges.width),
        ("height", height, ranges.height),
    ] {
        let pixels = value as f64;
        let problem = if !(range.lowest..=range.highest).contains(&pixels) {
            Problem::OutOfRange {
                value: pixels,
                range,
            }
        } else if (pixels - range.lowest) % step(&range) != 0.0 {
            Problem::OffStep {
                value: pixels,
                range,
            }
        } else {
            continue;
        };
        errors.push(FieldError::new(format!("{field}.{part}"), problem));
    }
    if errors.is_empty() {
        for (part, end, sensor) in [
            ("width", x.saturating_add(width), ranges.width.highest),
            ("height", y.saturating_add(height), ranges.height.highest),
        ] {
            if end as f64 > sensor {
                let problem = Problem::BeyondSensor { end, sensor };
                errors.push(FieldError::new(format!("{field}.{part}"), problem));
            }
        }
    }
    errors
}

/// The step in whole pixels, which is 1 if the camera names none.
fn step(range: &SettingRange) -> f64 {
    range.step.unwrap_or(1.0).round().max(1.0)
}

/// The possible number that is nearest to `value` and not above `highest`.
fn nearest(value: f64, highest: f64, range: &SettingRange) -> Option<f64> {
    let step = step(range);
    let last = ((highest.min(range.highest) - range.lowest) / step).floor();
    let wanted = ((value - range.lowest) / step).round();
    (last >= 0.0).then(|| range.lowest + wanted.clamp(0.0, last) * step)
}

/// The region that the camera can read and that is nearest to the given x, y, width and
/// height, for example to those that somebody drew.
///
/// A region that reaches over the edge moves back onto the sensor. Returns `None` if the
/// ranges allow no region at all.
pub fn nearest_region(wanted: [f64; 4], ranges: &CameraRanges) -> Option<ReadoutRegion> {
    let [x, y, width, height] = wanted;
    if !wanted.iter().all(|value| value.is_finite()) {
        return None;
    }
    let width = nearest(width, ranges.width.highest, &ranges.width)?;
    let height = nearest(height, ranges.height.highest, &ranges.height)?;
    let x = nearest(x, ranges.width.highest - width, &ranges.offset_x)?;
    let y = nearest(y, ranges.height.highest - height, &ranges.offset_y)?;
    let [x, y, width, height] = [x, y, width, height].map(|pixels| pixels as u64);
    ReadoutRegion::new(x, y, width, height).ok()
}

/// The largest region with at most `height` rows that keeps the middle and nearly the
/// proportions of `region`, or `None` if that is less than the camera can read.
pub fn smaller_region(
    region: ReadoutRegion,
    height: f64,
    ranges: &CameraRanges,
) -> Option<ReadoutRegion> {
    let [x, y, old_width, old_height] = region.to_array().map(|pixels| pixels as f64);
    let scale = (height / old_height).min(1.0);
    let down = |value: f64, range: &SettingRange| {
        let steps = ((value - range.lowest) / step(range)).floor();
        (steps >= 0.0).then(|| range.lowest + steps * step(range))
    };
    let width = down(old_width * scale, &ranges.width)?;
    let height = down(old_height * scale, &ranges.height)?;
    let middle = [
        x + (old_width - width) / 2.0,
        y + (old_height - height) / 2.0,
        width,
        height,
    ];
    nearest_region(middle, ranges)
}

/// Where a region of the sensor is in the upright image, which is turned clockwise by
/// `orientation`.
///
/// `sensor` is the width and height of the image before it is turned. Returns `None`
/// if the region is not inside.
pub fn to_upright(
    region: ReadoutRegion,
    sensor: (u64, u64),
    orientation: Orientation,
) -> Option<ReadoutRegion> {
    let [x, y, width, height] = region.to_array();
    let right = sensor.0.checked_sub(x.checked_add(width)?)?;
    let below = sensor.1.checked_sub(y.checked_add(height)?)?;
    let [x, y, width, height] = match orientation {
        Orientation::Deg0 => [x, y, width, height],
        Orientation::Deg90 => [below, x, height, width],
        Orientation::Deg180 => [right, below, width, height],
        Orientation::Deg270 => [y, right, height, width],
    };
    ReadoutRegion::new(x, y, width, height).ok()
}

/// The region of the sensor that is at `region` in the upright image. This undoes
/// [`to_upright`] with the same `sensor` and `orientation`.
pub fn from_upright(
    region: ReadoutRegion,
    sensor: (u64, u64),
    orientation: Orientation,
) -> Option<ReadoutRegion> {
    let (width, height) = sensor;
    match orientation {
        Orientation::Deg0 | Orientation::Deg180 => to_upright(region, sensor, orientation),
        Orientation::Deg90 => to_upright(region, (height, width), Orientation::Deg270),
        Orientation::Deg270 => to_upright(region, (height, width), Orientation::Deg90),
    }
}
