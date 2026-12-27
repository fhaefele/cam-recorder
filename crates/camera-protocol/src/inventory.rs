//! What is installed, for a command that looks at it and records nothing.

use cam_recorder_config::CameraReadback;

use crate::{
    BoardConnection, BoardFacts, CameraError, CameraLimits, PciLink, ReleaseReport, wire_struct,
};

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
    /// Another camera than the supported ones may lack some of it, which is no
    /// reason to hide it.
    pub state: Result<CameraState, CameraError>,
}

/// How a camera and its channel are set, which looking does not change.
#[derive(Clone, Debug, PartialEq)]
pub struct CameraState {
    /// The current settings, or why no recording can have them.
    pub settings: Result<CameraReadback, String>,
    /// For exactly these settings.
    pub limits: CameraLimits,
    pub ranges: SettingRanges,
    pub trigger: TriggerRouting,
}

/// What can be set. Region and offsets have the range of the whole sensor, whatever
/// the current region leaves.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SettingRanges {
    pub offset_x: SettingRange,
    pub offset_y: SettingRange,
    pub width: SettingRange,
    pub height: SettingRange,
    pub exposure_time_us: SettingRange,
    pub gain_db: SettingRange,
    pub black_level: SettingRange,
    pub gamma: SettingRange,
    pub frame_rate_hz: SettingRange,
    pub pulse_width_us: SettingRange,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SettingRange {
    pub lowest: f64,
    pub highest: f64,
    /// Distance between two values, or `None` if every value is possible.
    pub step: Option<f64>,
}

/// The names are those of the vendor.
#[derive(Clone, Debug, PartialEq)]
pub struct TriggerRouting {
    pub area_trigger_mode: String,
    pub link_trigger_source: String,
    /// Always stopped, because opening the board does that.
    pub trigger_state: String,
    pub pulse_width_us: f64,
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
    limits,
    ranges,
    trigger,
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
