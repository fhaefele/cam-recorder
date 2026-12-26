use std::collections::BTreeMap;

use cam_recorder_model::{CameraName, Orientation, PixelFormat, ReadoutRegion, SegmentWindow};

use crate::{
    error::{Bounds, ConfigError},
    filename::FilenameTemplate,
    float_text,
    number::Actual,
};

/// Everything a session file sets, apart from the recording directory.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub hardware: Hardware,
    /// Shared by all cameras of the group.
    pub pixel_format: PixelFormat,
    /// Two to four cameras.
    pub cameras: BTreeMap<CameraName, Camera>,
    pub recording: Recording,
    pub preview: Preview,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Hardware {
    pub board_serial: String,
    pub frame_rate_hz: f64,
    pub pulse_width_us: f64,
    /// Exports the frame trigger on Front GPO0.
    pub frame_trigger_output_enabled: bool,
}

impl Hardware {
    /// The only supported applet.
    pub const APPLET: &str = "Acq_QuadCXP12Area";
    /// The only supported source of frame triggers.
    pub const FRAME_TRIGGER_SOURCE: &str = "internal";
}

#[derive(Clone, Debug, PartialEq)]
pub struct Camera {
    /// The serial number of the camera, unique within the session.
    pub hardware_id: String,
    pub orientation: Orientation,
    pub settings: CameraSettings,
}

/// The settings that a camera holds and reports back.
#[derive(Clone, Debug, PartialEq)]
pub struct CameraSettings {
    pub readout_region: ReadoutRegion,
    pub exposure_time_us: f64,
    pub gain_db: f64,
    pub black_level: f64,
    pub gamma: f64,
    pub reverse_horizontal: bool,
    pub reverse_vertical: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Recording {
    pub filename: FilenameTemplate,
    pub window: SegmentWindow,
    pub boundary_timeout_ms: f64,
    /// Segments that may wait for or be in writing at once, at least 1.
    pub recording_capacity: u64,
    /// From 1 to `recording_capacity`.
    pub writer_workers: u64,
    /// From 0 to 9.
    pub gzip_compression_level: u8,
    pub auto_recovery: bool,
    pub keyboard_enabled: bool,
    pub keyboard_binding: KeyboardBinding,
    pub front_gpio_enabled: bool,
    pub front_gpio_active_edge: GpioEdge,
    pub front_gpio_debounce_ms: f64,
    pub acknowledgement_board_index: u64,
    pub acknowledgement_pulse_ms: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpioEdge {
    Rising,
    Falling,
}

impl GpioEdge {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Rising => "rising",
            Self::Falling => "falling",
        }
    }
}

/// `Ctrl+` and an ASCII letter other than C, which stops the recorder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyboardBinding {
    text: String,
    letter: char,
}

impl KeyboardBinding {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let (modifier, key) = text.split_once('+')?;
        let mut characters = key.chars();
        let letter = characters.next()?.to_ascii_lowercase();
        let valid = modifier.eq_ignore_ascii_case("ctrl")
            && characters.next().is_none()
            && letter.is_ascii_lowercase()
            && letter != 'c';
        valid.then(|| Self {
            text: text.to_owned(),
            letter,
        })
    }

    /// As the operator spelled it.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The lowercase letter to press together with Ctrl.
    pub const fn letter(&self) -> char {
        self.letter
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    pub enabled: bool,
    /// 0 lets the system choose a free port.
    pub port: u16,
    pub max_width: u16,
    pub max_height: u16,
    pub frame_rate_hz: u8,
    pub worker_cpu_percent: u8,
    pub worker_memory_mib: u16,
}

/// A time that has to end before the next frame trigger.
#[derive(Clone, Debug, PartialEq)]
pub struct TimingLimit {
    /// The key path, always with the name of the camera it applies to.
    pub field: String,
    pub actual_us: f64,
    pub frame_period_us: f64,
}

impl TimingLimit {
    pub fn is_met(&self) -> bool {
        self.actual_us < self.frame_period_us
    }

    fn error(&self) -> ConfigError {
        let period = float_text::shortest(self.frame_period_us);
        let bounds = Bounds {
            exclusive_maximum: Some(self.frame_period_us),
            ..Bounds::default()
        };
        ConfigError::new(
            &self.field,
            format_args!("must be shorter than the frame period ({period} us)"),
        )
        .measured(Actual::Float(self.actual_us), "us", bounds)
    }
}

impl Settings {
    /// Every exposure and the trigger pulse, compared with the frame period.
    ///
    /// Reading a session does not enforce these limits, so that a report can
    /// show all of them. Whoever starts a camera calls [`Self::check_timing`].
    ///
    /// An exposure is named after its camera even if it is inherited from
    /// `[camera]`, because the limit applies to what each camera ends up with.
    pub fn timing_limits(&self) -> Vec<TimingLimit> {
        let frame_period_us = 1_000_000.0 / self.hardware.frame_rate_hz;
        let limit = |field: String, actual_us| TimingLimit {
            field,
            actual_us,
            frame_period_us,
        };
        self.cameras
            .iter()
            .map(|(name, camera)| {
                limit(
                    format!("{name}.exposure_time_us"),
                    camera.settings.exposure_time_us,
                )
            })
            .chain([limit(
                "hardware.pulse_width_us".to_owned(),
                self.hardware.pulse_width_us,
            )])
            .collect()
    }

    /// The first broken timing limit as an error.
    pub fn check_timing(&self) -> Result<(), ConfigError> {
        match self.timing_limits().iter().find(|limit| !limit.is_met()) {
            None => Ok(()),
            Some(limit) => Err(limit.error()),
        }
    }
}
