//! The settings that Camera Tuning changes while a session runs.

use std::collections::BTreeMap;

use cam_recorder_model::{CameraName, Orientation, PixelFormat, SegmentWindow};

use crate::{
    error::ConfigError,
    number::Number,
    parse,
    session::{RequestedSession, Session},
    settings::CameraSettings,
    table::{FloatLimits, IntegerLimits},
};

/// A complete set of tunable settings that nobody has checked yet.
///
/// The numbers have the types in which a browser sends them, so that a wrong one can
/// be named instead of being cut to something valid.
/// [`Session::with_tuned_values`] checks them.
#[derive(Clone, Debug, PartialEq)]
pub struct TunedValues {
    pub pixel_format: PixelFormat,
    pub frame_rate_hz: f64,
    pub pre_trigger_frames: i64,
    pub post_trigger_frames: i64,
    /// All cameras of the session and no others.
    pub cameras: BTreeMap<CameraName, TunedCamera>,
}

/// The tunable settings of one camera.
#[derive(Clone, Debug, PartialEq)]
pub struct TunedCamera {
    /// x, y, width and height in pixels of the sensor.
    pub readout_region: [i64; 4],
    pub exposure_time_us: f64,
    pub gain_db: f64,
    pub black_level: f64,
    pub gamma: f64,
    pub reverse_horizontal: bool,
    pub reverse_vertical: bool,
    pub orientation_degrees: i64,
}

impl Session {
    pub fn tuned_values(&self) -> TunedValues {
        let settings = self.settings();
        let camera = |camera: &crate::Camera| TunedCamera {
            // A region never exceeds 63 bits.
            readout_region: camera
                .settings
                .readout_region
                .to_array()
                .map(|pixels| i64::try_from(pixels).unwrap_or(i64::MAX)),
            exposure_time_us: camera.settings.exposure_time_us,
            gain_db: camera.settings.gain_db,
            black_level: camera.settings.black_level,
            gamma: camera.settings.gamma,
            reverse_horizontal: camera.settings.reverse_horizontal,
            reverse_vertical: camera.settings.reverse_vertical,
            orientation_degrees: camera.orientation.degrees().into(),
        };
        TunedValues {
            pixel_format: settings.pixel_format,
            frame_rate_hz: settings.hardware.frame_rate_hz,
            pre_trigger_frames: settings.recording.window.pre_trigger_frames().into(),
            post_trigger_frames: settings.recording.window.post_trigger_frames().into(),
            cameras: settings
                .cameras
                .iter()
                .map(|(name, settings)| (*name, camera(settings)))
                .collect(),
        }
    }

    /// This session with other tunable settings, which have to follow the rules for a
    /// session file. All other settings stay.
    ///
    /// Returns every error, each with the field of its camera, such as
    /// `camera2.gain_db`.
    pub fn with_tuned_values(
        &self,
        values: &TunedValues,
    ) -> Result<RequestedSession, Vec<ConfigError>> {
        let mut settings = self.settings().clone();
        if !settings.cameras.keys().eq(values.cameras.keys()) {
            return Err(vec![ConfigError::with_message(
                "cameras",
                "the settings must be those of all cameras of the session and no others".to_owned(),
            )]);
        }
        let mut errors = Vec::new();
        settings.pixel_format = values.pixel_format;
        let rate = Number::from_float(values.frame_rate_hz);
        keep(
            &mut settings.hardware.frame_rate_hz,
            parse::checked_frame_rate("hardware.frame_rate_hz", &rate),
            &mut errors,
        );
        keep(&mut settings.recording.window, window(values), &mut errors);

        for (name, camera) in &mut settings.cameras {
            let tuned = &values.cameras[name];
            let float = |key: &str, limits: FloatLimits, value| {
                limits.check(&format!("{name}.{key}"), &Number::from_float(value))
            };
            let CameraSettings {
                readout_region,
                exposure_time_us,
                gain_db,
                black_level,
                gamma,
                reverse_horizontal,
                reverse_vertical,
            } = &mut camera.settings;
            let region = tuned.readout_region.map(Number::from_integer);
            keep(
                readout_region,
                parse::checked_region(&format!("{name}.roi"), &region),
                &mut errors,
            );
            for (setting, checked) in [
                (
                    exposure_time_us,
                    float("exposure_time_us", parse::EXPOSURE, tuned.exposure_time_us),
                ),
                (gain_db, float("gain_db", parse::GAIN, tuned.gain_db)),
                (
                    black_level,
                    float("black_level", parse::BLACK_LEVEL, tuned.black_level),
                ),
                (gamma, float("gamma", parse::GAMMA, tuned.gamma)),
            ] {
                keep(setting, checked, &mut errors);
            }
            *reverse_horizontal = tuned.reverse_horizontal;
            *reverse_vertical = tuned.reverse_vertical;
            keep(
                &mut camera.orientation,
                orientation(
                    &format!("{name}.orientation_degrees"),
                    tuned.orientation_degrees,
                ),
                &mut errors,
            );
        }
        if !errors.is_empty() {
            return Err(errors);
        }
        self.with_settings(settings).map_err(|error| vec![error])
    }
}

fn keep<T>(setting: &mut T, checked: Result<T, ConfigError>, errors: &mut Vec<ConfigError>) {
    match checked {
        Ok(value) => *setting = value,
        Err(error) => errors.push(error),
    }
}

fn window(values: &TunedValues) -> Result<SegmentWindow, ConfigError> {
    let frames = |key: &str, frames, least| {
        IntegerLimits::at_least(least, "frames")
            .check(&format!("recording.{key}"), &Number::from_integer(frames))
    };
    parse::checked_window(
        frames("pre_trigger_frames", values.pre_trigger_frames, 0)?,
        frames("post_trigger_frames", values.post_trigger_frames, 1)?,
    )
}

fn orientation(path: &str, degrees: i64) -> Result<Orientation, ConfigError> {
    let degrees = parse::ORIENTATION.check(path, &Number::from_integer(degrees))?;
    Orientation::try_from(degrees).map_err(|error| ConfigError::new(path, error))
}
