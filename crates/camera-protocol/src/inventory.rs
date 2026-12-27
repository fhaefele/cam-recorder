//! What is installed, for a command that looks at it and records nothing.

use std::fmt::Display;

use cam_recorder_model::PixelFormat;

use crate::{
    BoardConnection, BoardFacts, CameraError, CameraLimits, PciLink, ReleaseReport, wire_struct,
};

/// The only model that a recording accepts.
pub const CAMERA_MODEL: &str = "a2A2448-210cm";

/// Refuses a camera of another model than [`CAMERA_MODEL`]. `camera` is its name in the error.
pub fn check_camera_model(camera: impl Display, model: &str) -> Result<(), CameraError> {
    if model == CAMERA_MODEL {
        return Ok(());
    }
    Err(CameraError::failed(format_args!(
        "unsupported camera model {model} of {camera}, expected {CAMERA_MODEL}, connect such a \
         camera instead"
    )))
}

/// The only message of a process that looks for cameras.
#[derive(Clone, Debug, PartialEq)]
pub struct Discovery {
    pub found: Result<Inventory, CameraError>,
    /// The state of pulses and outputs, or `None` if the board was not touched.
    /// Opening a board always stops its pulses and lowers its outputs.
    pub released: Option<ReleaseReport>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Inventory {
    pub board: BoardFacts,
    /// `None` if the system does not tell it.
    pub connection: Option<BoardConnection>,
    /// In the order of their connectors.
    pub cameras: Vec<FoundCamera>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FoundCamera {
    pub serial: String,
    /// See [`check_camera_model`]. A search shows cameras of every model.
    pub model: String,
    /// The connector on the board, from 1.
    pub connector: u8,
    /// The DMA channel, from 0. It does not depend on the connector.
    pub channel: u8,
    /// Speed and number of the links in use, in the words of the camera, such as
    /// `CXP12_X1`.
    ///
    /// The errors that a camera has counted on its link are not here. Their number alone
    /// says nothing, see [`LinkErrorRise`](crate::LinkErrorRise).
    pub link: Result<String, CameraError>,
    /// An error only if the camera does not answer.
    pub state: Result<CameraState, CameraError>,
}

/// Something that a camera or its channel tells. One that cannot be read says nothing about
/// the others.
pub type Fact<T> = Result<T, CameraError>;

/// What a camera and its channel tell while a search has the board open.
///
/// This need not be what the last recording has used. An exposure below 121 us was 121 us
/// after the board had been closed and opened again, and longer ones had stayed. The settings
/// of the channel are the defaults of the vendor after each opening.
#[derive(Clone, Debug, PartialEq)]
pub struct CameraState {
    pub settings: CurrentSettings,
    /// The supported formats that the description of the camera names. A camera can still
    /// refuse one of them, for example together with another setting.
    pub pixel_formats: Fact<Vec<PixelFormat>>,
    /// For exactly these settings.
    pub limits: Fact<CameraLimits>,
    pub ranges: SettingRanges,
    pub trigger: TriggerRouting,
}

/// Another program can leave settings here that no recording can have.
#[derive(Clone, Debug, PartialEq)]
pub struct CurrentSettings {
    pub offset_x: Fact<u64>,
    pub offset_y: Fact<u64>,
    pub width: Fact<u64>,
    pub height: Fact<u64>,
    /// The name that the camera uses, also if the format is not supported.
    pub pixel_format: Fact<String>,
    pub exposure_time_us: Fact<f64>,
    pub gain_db: Fact<f64>,
    pub black_level: Fact<f64>,
    pub gamma: Fact<f64>,
    pub reverse_horizontal: Fact<bool>,
    pub reverse_vertical: Fact<bool>,
}

/// The ends of each setting, whatever the current region leaves. A value between them can
/// still be refused: the offsets end at the last pixel of the sensor, but offset and size
/// together must fit on it.
#[derive(Clone, Debug, PartialEq)]
pub struct SettingRanges {
    pub offset_x: Fact<SettingRange>,
    pub offset_y: Fact<SettingRange>,
    pub width: Fact<SettingRange>,
    pub height: Fact<SettingRange>,
    pub exposure_time_us: Fact<SettingRange>,
    pub gain_db: Fact<SettingRange>,
    pub black_level: Fact<SettingRange>,
    pub gamma: Fact<SettingRange>,
    /// That of the board. It says nothing about the camera, see [`CameraState::limits`].
    pub frame_rate_hz: Fact<SettingRange>,
    pub pulse_width_us: Fact<SettingRange>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SettingRange {
    pub lowest: f64,
    pub highest: f64,
    /// Distance between two values, or `None` if the camera does not tell it. It can still
    /// round a value then.
    pub step: Option<f64>,
}

/// How the channel is set after the board was opened, which resets it. The names are those of
/// the vendor, or a number if the library has no name for the value.
#[derive(Clone, Debug, PartialEq)]
pub struct TriggerRouting {
    pub area_trigger_mode: Fact<String>,
    /// Usually `0`, the default. Each camera listens to the generator of its own channel then.
    pub link_trigger_source: Fact<String>,
    /// Always stopped, because opening the board does that.
    pub trigger_state: Fact<String>,
    pub pulse_width_us: Fact<f64>,
}

wire_struct!(Discovery { found, released });
wire_struct!(Inventory {
    board,
    connection,
    cameras,
});
wire_struct!(FoundCamera {
    serial,
    model,
    connector,
    channel,
    link,
    state,
});
wire_struct!(CameraState {
    settings,
    pixel_formats,
    limits,
    ranges,
    trigger,
});
wire_struct!(CurrentSettings {
    offset_x,
    offset_y,
    width,
    height,
    pixel_format,
    exposure_time_us,
    gain_db,
    black_level,
    gamma,
    reverse_horizontal,
    reverse_vertical,
});
wire_struct!(SettingRanges {
    offset_x,
    offset_y,
    width,
    height,
    exposure_time_us,
    gain_db,
    black_level,
    gamma,
    frame_rate_hz,
    pulse_width_us,
});
wire_struct!(SettingRange {
    lowest,
    highest,
    step,
});
wire_struct!(TriggerRouting {
    area_trigger_mode,
    link_trigger_source,
    trigger_state,
    pulse_width_us,
});
wire_struct!(CameraLimits {
    sensor_hz,
    link_hz,
    exposure_us,
    readout_us,
});
wire_struct!(BoardConnection { current, highest });
wire_struct!(PciLink {
    gigatransfers_per_s,
    lanes,
});
