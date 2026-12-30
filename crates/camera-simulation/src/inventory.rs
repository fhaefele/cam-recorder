use cam_recorder_camera_protocol::{
    BOARD_MODELS, BoardConnection, BoardFacts, CAMERA_MODEL, CameraLimits, CameraState,
    CurrentSettings, FoundCamera, Inventory, PciLink, SettingRange, SettingRanges,
    TRANSFER_CLOCK_HZ, TriggerRouting,
};
use cam_recorder_config::Hardware;
use cam_recorder_model::PixelFormat;

use crate::{TOLERANCE, readout_us};

const WIDTH: u64 = 2448;
const HEIGHT: u64 = 2048;

/// A board with the cameras `synthetic-1` and `synthetic-2`, which any session can
/// use.
pub fn inventory() -> Inventory {
    with_cameras(2)
}

pub(crate) fn with_cameras(count: u8) -> Inventory {
    let link = PciLink {
        gigatransfers_per_s: 8.0,
        lanes: 8,
    };
    Inventory {
        board: BoardFacts {
            serial: "synthetic-board".to_owned(),
            model: BOARD_MODELS[0].to_owned(),
            applet: Hardware::APPLET.to_owned(),
            sdk_version: "0.0".to_owned(),
        },
        front_reference_high: Ok(true),
        connection: Some(BoardConnection {
            current: link,
            highest: Some(link),
        }),
        cameras: (1..=count).map(camera).collect(),
    }
}

fn camera(connector: u8) -> FoundCamera {
    let exposure_us = 1000.0;
    let readout_us = readout_us(HEIGHT);
    let range = |lowest, highest, step| {
        Ok(SettingRange {
            lowest,
            highest,
            step,
            tolerance: TOLERANCE,
        })
    };
    let (width, height) = (WIDTH as f64, HEIGHT as f64);
    FoundCamera {
        serial: format!("synthetic-{connector}"),
        model: CAMERA_MODEL.to_owned(),
        connector,
        channel: connector - 1,
        link: Ok("simulated".to_owned()),
        state: Ok(CameraState {
            transfer_clock_hz: Ok(TRANSFER_CLOCK_HZ),
            settings: CurrentSettings {
                offset_x: Ok(0),
                offset_y: Ok(0),
                width: Ok(WIDTH),
                height: Ok(HEIGHT),
                pixel_format: Ok(PixelFormat::Mono8.name().to_owned()),
                exposure_time_us: Ok(exposure_us),
                gain_db: Ok(0.0),
                black_level: Ok(0.0),
                gamma: Ok(1.0),
                reverse_horizontal: Ok(false),
                reverse_vertical: Ok(false),
                acquisition_frame_rate_enable: Ok(false),
            },
            pixel_formats: Ok(PixelFormat::ALL.into()),
            limits: Ok(CameraLimits {
                sensor_hz: 1e6 / readout_us,
                link_hz: 1.25e6 / readout_us,
                exposure_us,
                readout_us,
            }),
            ranges: SettingRanges {
                offset_x: range(0.0, width - 1.0, Some(4.0)),
                offset_y: range(0.0, height - 1.0, Some(4.0)),
                width: range(4.0, width, Some(4.0)),
                height: range(4.0, height, Some(4.0)),
                exposure_time_us: range(1.0, 1e7, Some(1.0)),
                gain_db: range(0.0, 24.0, None),
                black_level: range(0.0, 255.0, None),
                gamma: range(0.25, 2.0, None),
                frame_rate_hz: range(0.5, 1e6, None),
                pulse_width_us: range(0.1, 1e6, None),
            },
            trigger: TriggerRouting {
                area_trigger_mode: Ok("Generator".to_owned()),
                link_trigger_source: Ok("Simulated".to_owned()),
                trigger_state: Ok("Stopped".to_owned()),
                pulse_width_us: Ok(100.0),
            },
        }),
    }
}
