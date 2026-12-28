//! What the cameras and the board can be set to, and drafts that respect it.

use std::{collections::BTreeMap, error::Error, fmt};

use cam_recorder_config::{AppliedSession, ConfigError, RequestedSession, TunedValues};
use cam_recorder_model::{CameraName, PixelFormat};

use crate::{
    field::{CameraField, Field},
    region,
};

/// The values that one setting can have.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SettingRange {
    pub lowest: f64,
    pub highest: f64,
    /// Distance between two values, counted from the lowest one, or `None` if every
    /// value is possible.
    pub step: Option<f64>,
}

impl SettingRange {
    fn contains(&self, value: f64) -> bool {
        (self.lowest..=self.highest).contains(&value)
    }

    /// The highest possible value that is not above `value`.
    ///
    /// Without a step it is a multiple of `unit`, so that nobody has to read a number
    /// with 15 digits.
    pub(crate) fn at_most(&self, value: f64, unit: f64) -> Option<f64> {
        let value = value.min(self.highest);
        let rounded = match self.step {
            // The small part keeps a value that is on a step already.
            Some(step) if step > 0.0 => {
                self.lowest + ((value - self.lowest) / step + 1e-9).floor() * step
            }
            _ => (value / unit).floor() * unit,
        };
        // 0.01 is no exact float, so clean the last digits.
        let clean = (rounded * 1e6).round() / 1e6;
        let rounded = if clean <= value { clean } else { rounded };
        self.contains(rounded).then_some(rounded)
    }
}

/// What one camera can be set to with its current binning.
#[derive(Clone, Debug, PartialEq)]
pub struct CameraRanges {
    pub pixel_formats: Vec<PixelFormat>,
    pub offset_x: SettingRange,
    pub offset_y: SettingRange,
    /// The maximum image width with zero horizontal offset.
    pub width: SettingRange,
    /// The maximum image height with zero vertical offset.
    pub height: SettingRange,
    pub exposure_time_us: SettingRange,
    pub gain_db: SettingRange,
    pub black_level: SettingRange,
    pub gamma: SettingRange,
}

/// What the group can be set to.
#[derive(Clone, Debug, PartialEq)]
pub struct Limits {
    /// Of the board that generates the frame triggers.
    pub frame_rate_hz: SettingRange,
    /// A frame period has to be longer by this share than the shortest one that a
    /// camera can follow, because a camera ignores a trigger that comes too early.
    pub rate_margin: f64,
    /// The values for a camera that is missing here are only checked by reading them back.
    pub cameras: BTreeMap<CameraName, CameraRanges>,
}

/// A setting that cannot be used, for the place where the operator entered it.
#[derive(Clone, Debug, PartialEq)]
pub struct FieldError {
    /// The key in the session file. A part of the region extends it, as in
    /// `camera2.roi.width`.
    pub field: String,
    pub problem: Problem,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Problem {
    /// It breaks a rule for session files.
    Rule(ConfigError),
    /// The camera or the board cannot be set to it.
    OutOfRange {
        value: f64,
        range: SettingRange,
    },
    /// It lies between two possible values.
    OffStep {
        value: f64,
        range: SettingRange,
    },
    /// The region ends outside the available image.
    BeyondSensor {
        end: f64,
        sensor: f64,
    },
    UnsupportedFormat(PixelFormat),
    /// The exposure does not end early enough before the next frame trigger.
    ExposureTooLong {
        exposure_us: f64,
        longest_us: f64,
    },
    /// The camera or its connection cannot deliver the frame rate with these settings.
    CameraTooSlow {
        camera: CameraName,
        highest_rate_hz: f64,
    },
    /// The frame grabber cannot pass on the images of all cameras at this rate.
    BoardTooSlow {
        highest_rate_hz: f64,
    },
    /// The camera did not tell how fast it can be, so nothing is known.
    UnknownRate,
    /// The camera or the board has another value than it was given.
    Differs {
        requested: String,
        reported: String,
    },
}

impl FieldError {
    pub(crate) fn new(field: impl fmt::Display, problem: Problem) -> Self {
        Self {
            field: field.to_string(),
            problem,
        }
    }
}

impl From<ConfigError> for FieldError {
    fn from(error: ConfigError) -> Self {
        Self::new(error.field().to_owned(), Problem::Rule(error))
    }
}

impl fmt::Display for FieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let field = &self.field;
        match &self.problem {
            Problem::Rule(error) => error.fmt(f),
            Problem::OutOfRange { value, range } => write!(
                f,
                "{field} must be from {} to {} (got {value})",
                range.lowest, range.highest
            ),
            Problem::OffStep { value, range } => write!(
                f,
                "{field} must be {} plus a multiple of {} (got {value})",
                range.lowest,
                range.step.unwrap_or(1.0)
            ),
            Problem::BeyondSensor { end, sensor } => write!(
                f,
                "{field} makes the region end at {end}, but only {sensor} pixels are available"
            ),
            Problem::UnsupportedFormat(format) => {
                write!(f, "{field} cannot be {format} on every camera")
            }
            Problem::ExposureTooLong {
                exposure_us,
                longest_us,
            } => write!(
                f,
                "{field} must be at most {:.2} us at this frame rate (got {exposure_us})",
                round_down(*longest_us)
            ),
            Problem::CameraTooSlow {
                camera,
                highest_rate_hz,
            } => write!(
                f,
                "{field} is too high, {camera} delivers at most {:.2} Hz with its other settings",
                round_down(*highest_rate_hz)
            ),
            Problem::BoardTooSlow { highest_rate_hz } => write!(
                f,
                "{field} is too high, the frame grabber passes on the images of all cameras at \
                 most at {:.2} Hz",
                round_down(*highest_rate_hz)
            ),
            Problem::UnknownRate => {
                write!(f, "{field} cannot be checked, the camera reports no limit")
            }
            Problem::Differs {
                requested,
                reported,
            } => write!(
                f,
                "{field} was set to {requested}, but reads back as {reported}"
            ),
        }
    }
}

impl Error for FieldError {}

/// Two digits that are never above the value, so that the shown limit is possible.
fn round_down(value: f64) -> f64 {
    (value * 100.0).floor() / 100.0
}

/// Checks every single value of a draft and returns the session that it describes.
///
/// Whether the values fit together is a question for
/// [`check_exposure`](crate::check_exposure), because the operator changes one after
/// the other. A value that is already in effect is never refused.
///
/// A number between two steps is only refused for the region. The camera rounds any
/// other one, and the applied settings show the result.
pub fn check_draft(
    applied: &AppliedSession,
    values: &TunedValues,
    limits: &Limits,
) -> Result<RequestedSession, Vec<FieldError>> {
    let checked = applied.with_tuned_values(values);
    let mut errors: Vec<FieldError> = Vec::new();
    let broken = match &checked {
        Ok(_) => &[][..],
        Err(broken) => broken,
    };
    errors.extend(broken.iter().cloned().map(FieldError::from));

    let now = applied.tuned_values();
    let mut found = Vec::new();
    let mut check = |field: Field, value: f64, now: f64, range: &SettingRange| {
        if value != now && !range.contains(value) {
            let range = *range;
            found.push(FieldError::new(field, Problem::OutOfRange { value, range }));
        }
    };
    check(
        Field::FrameRate,
        values.frame_rate_hz,
        now.frame_rate_hz,
        &limits.frame_rate_hz,
    );
    for (name, ranges) in &limits.cameras {
        let (Some(camera), Some(now)) = (values.cameras.get(name), now.cameras.get(name)) else {
            continue;
        };
        for (field, value, now, range) in [
            (
                CameraField::ExposureTime,
                camera.exposure_time_us,
                now.exposure_time_us,
                &ranges.exposure_time_us,
            ),
            (
                CameraField::Gain,
                camera.gain_db,
                now.gain_db,
                &ranges.gain_db,
            ),
            (
                CameraField::BlackLevel,
                camera.black_level,
                now.black_level,
                &ranges.black_level,
            ),
            (CameraField::Gamma, camera.gamma, now.gamma, &ranges.gamma),
        ] {
            check(Field::Camera(*name, field), value, now, range);
        }
    }
    for (name, ranges) in &limits.cameras {
        let region = |values: &TunedValues| Some(values.cameras.get(name)?.readout_region);
        if let Some(wanted) = region(values).filter(|wanted| Some(*wanted) != region(&now)) {
            found.extend(region::check(*name, wanted, ranges));
        }
    }
    let format = values.pixel_format;
    if format != now.pixel_format
        && limits
            .cameras
            .values()
            .any(|ranges| !ranges.pixel_formats.contains(&format))
    {
        let problem = Problem::UnsupportedFormat(format);
        found.push(FieldError::new(Field::PixelFormat, problem));
    }
    // The rule of the session file explains the same value better.
    found.retain(|error| {
        let is_known = |known: &FieldError| error.field.starts_with(&known.field);
        !errors.iter().any(is_known)
    });
    errors.extend(found);
    match checked {
        Ok(session) if errors.is_empty() => Ok(session),
        _ => Err(errors),
    }
}

/// Like [`check_draft`], but values that are as wrong in the draft `now` are no reason to
/// refuse others. So two wrong ones can be corrected one after the other.
pub(crate) fn check_edit(
    applied: &AppliedSession,
    now: &TunedValues,
    values: &TunedValues,
    limits: &Limits,
) -> Result<RequestedSession, Vec<FieldError>> {
    check_draft(applied, values, limits).or_else(|mut errors| {
        let known = check_draft(applied, now, limits).err().unwrap_or_default();
        errors.retain(|error| !known.contains(error));
        match applied.with_tuned_values(values) {
            Ok(session) if errors.is_empty() => Ok(session),
            _ => Err(errors),
        }
    })
}
