//! The settings that can be tuned, by name.

use std::{collections::BTreeSet, fmt, str::FromStr};

use cam_recorder_config::{Session, TunedValues, is_same_frame_rate};
use cam_recorder_model::CameraName;

/// One tunable setting. Its text is the key in the session file, such as
/// `camera2.gain_db`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Field {
    PixelFormat,
    FrameRate,
    PreTriggerFrames,
    PostTriggerFrames,
    Camera(CameraName, CameraField),
}

/// One tunable setting that each camera has for itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CameraField {
    ReadoutRegion,
    ExposureTime,
    Gain,
    BlackLevel,
    Gamma,
    ReverseHorizontal,
    ReverseVertical,
    Orientation,
}

impl CameraField {
    pub const ALL: [Self; 8] = [
        Self::ReadoutRegion,
        Self::ExposureTime,
        Self::Gain,
        Self::BlackLevel,
        Self::Gamma,
        Self::ReverseHorizontal,
        Self::ReverseVertical,
        Self::Orientation,
    ];

    pub const fn key(self) -> &'static str {
        match self {
            Self::ReadoutRegion => "roi",
            Self::ExposureTime => "exposure_time_us",
            Self::Gain => "gain_db",
            Self::BlackLevel => "black_level",
            Self::Gamma => "gamma",
            Self::ReverseHorizontal => "reverse_horizontal",
            Self::ReverseVertical => "reverse_vertical",
            Self::Orientation => "orientation_degrees",
        }
    }
}

impl Field {
    pub fn all() -> impl Iterator<Item = Self> {
        let cameras = CameraName::ALL.into_iter().flat_map(|camera| {
            CameraField::ALL
                .into_iter()
                .map(move |field| Self::Camera(camera, field))
        });
        [
            Self::PixelFormat,
            Self::FrameRate,
            Self::PreTriggerFrames,
            Self::PostTriggerFrames,
        ]
        .into_iter()
        .chain(cameras)
    }

    pub(crate) const fn table_and_key(self) -> (&'static str, &'static str) {
        match self {
            Self::PixelFormat => ("camera", "pixel_format"),
            Self::FrameRate => ("hardware", "frame_rate_hz"),
            Self::PreTriggerFrames => ("recording", "pre_trigger_frames"),
            Self::PostTriggerFrames => ("recording", "post_trigger_frames"),
            Self::Camera(camera, field) => (camera.as_str(), field.key()),
        }
    }
}

impl fmt::Display for Field {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (table, key) = self.table_and_key();
        write!(f, "{table}.{key}")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownField(pub String);

impl fmt::Display for UnknownField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} is no setting that can be tuned", self.0)
    }
}

impl std::error::Error for UnknownField {}

impl FromStr for Field {
    type Err = UnknownField;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::all()
            .find(|field| field.to_string() == text)
            .ok_or_else(|| UnknownField(text.to_owned()))
    }
}

/// The settings that differ between two states of one session. The noise of a frame
/// rate that was read back is no difference.
///
/// A changed [`Field::PixelFormat`] concerns every camera. The orientation and the
/// frames of a recording change nothing in a camera.
pub fn changes(before: &Session, after: &Session) -> BTreeSet<Field> {
    let rate = |session: &Session| session.settings().hardware.frame_rate_hz;
    let is_same_rate = is_same_frame_rate(rate(before), rate(after));
    let (before, after) = (before.tables(), after.tables());
    Field::all()
        .filter(|field| {
            let (table, key) = field.table_and_key();
            let value = |tables: &cam_recorder_config::Tables| tables.get(table)?.get(key).cloned();
            value(&before) != value(&after) && !(*field == Field::FrameRate && is_same_rate)
        })
        .collect()
}

/// Copies one setting of a camera to all others. Does nothing for an unknown camera.
pub(crate) fn copy(values: &mut TunedValues, from: CameraName, field: CameraField) {
    if let Some(source) = values.cameras.get(&from).cloned() {
        for camera in values.cameras.values_mut() {
            take(camera, &source, field);
        }
    }
}

/// Gives one setting the value that it has in `other`.
pub(crate) fn reset(values: &mut TunedValues, other: &TunedValues, field: Field) {
    match field {
        Field::PixelFormat => values.pixel_format = other.pixel_format,
        Field::FrameRate => values.frame_rate_hz = other.frame_rate_hz,
        Field::PreTriggerFrames => values.pre_trigger_frames = other.pre_trigger_frames,
        Field::PostTriggerFrames => values.post_trigger_frames = other.post_trigger_frames,
        Field::Camera(name, field) => {
            if let (Some(camera), Some(other)) =
                (values.cameras.get_mut(&name), other.cameras.get(&name))
            {
                take(camera, other, field);
            }
        }
    }
}

fn take(
    camera: &mut cam_recorder_config::TunedCamera,
    other: &cam_recorder_config::TunedCamera,
    field: CameraField,
) {
    match field {
        CameraField::ReadoutRegion => camera.readout_region = other.readout_region,
        CameraField::ExposureTime => camera.exposure_time_us = other.exposure_time_us,
        CameraField::Gain => camera.gain_db = other.gain_db,
        CameraField::BlackLevel => camera.black_level = other.black_level,
        CameraField::Gamma => camera.gamma = other.gamma,
        CameraField::ReverseHorizontal => camera.reverse_horizontal = other.reverse_horizontal,
        CameraField::ReverseVertical => camera.reverse_vertical = other.reverse_vertical,
        CameraField::Orientation => camera.orientation_degrees = other.orientation_degrees,
    }
}
