use cam_recorder_camera_protocol::{
    BoardConnection, BoardFacts, CameraLimits, CameraState, FoundCamera, Inventory, PciLink,
    SettingRange, SettingRanges, TriggerRouting,
};
use cam_recorder_config::{CameraReadback, CameraSettings};
use cam_recorder_model::{PixelFormat, ReadoutRegion};

use crate::readout_us;

const WIDTH: u64 = 2448;
const HEIGHT: u64 = 2048;

/// A board with the cameras `synthetic-1` and `synthetic-2`, which any session can
/// use.
pub fn inventory() -> Inventory {
    let link = PciLink {
        gigatransfers_per_s: 8.0,
        lanes: 8,
    };
    Inventory {
        board: BoardFacts {
            serial: "synthetic-board".to_owned(),
            model: "simulated".to_owned(),
            applet: "simulated".to_owned(),
            sdk_version: "0.0".to_owned(),
        },
        connection: Some(BoardConnection {
            current: link,
            highest: link,
        }),
        cameras: [1, 2].map(camera).into(),
    }
}

fn camera(connector: u8) -> FoundCamera {
    let exposure_us = 1000.0;
    let readout_us = readout_us(HEIGHT);
    // The whole sensor is a valid region.
    let region = ReadoutRegion::new(0, 0, WIDTH, HEIGHT).map_err(|error| error.to_string());
    let settings = region.map(|readout_region| CameraReadback {
        pixel_format: PixelFormat::Mono8,
        settings: CameraSettings {
            readout_region,
            exposure_time_us: exposure_us,
            gain_db: 0.0,
            black_level: 0.0,
            gamma: 1.0,
            reverse_horizontal: false,
            reverse_vertical: false,
        },
    });
    let range = |lowest, highest, step| SettingRange {
        lowest,
        highest,
        step,
    };
    let (width, height) = (WIDTH as f64, HEIGHT as f64);
    FoundCamera {
        serial: format!("synthetic-{connector}"),
        model: "simulated".to_owned(),
        connector,
        channel: connector - 1,
        link: Ok("simulated".to_owned()),
        state: Ok(CameraState {
            settings,
            limits: CameraLimits {
                sensor_hz: 1e6 / readout_us,
                link_hz: 1.25e6 / readout_us,
                exposure_us,
                readout_us,
            },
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
                area_trigger_mode: "Generator".to_owned(),
                link_trigger_source: "Simulated".to_owned(),
                trigger_state: "Stopped".to_owned(),
                pulse_width_us: 100.0,
            },
        }),
    }
}
