//! Looking at the board and its cameras without changing a setting.

use basler_framegrabber::{
    Camera, Error, Result,
    parameter::{self as p, Limits, Number},
};
use cam_recorder_camera_protocol::{
    BoardConnection, CameraState, FoundCamera, Inventory, SettingRange, SettingRanges,
    TriggerRouting,
};

use crate::{configuration, driver, error::Channels, grabber::FrameGrabber};

pub fn inventory(grabber: &impl FrameGrabber, connection: Option<BoardConnection>) -> Inventory {
    let mut cameras = grabber.cameras();
    cameras.sort_by_key(|camera| camera.port);
    let cameras = cameras.into_iter().map(|camera| found(grabber, camera));
    Inventory {
        board: grabber.board(),
        connection,
        cameras: cameras.collect(),
    }
}

fn found(grabber: &impl FrameGrabber, camera: Camera) -> FoundCamera {
    let state = state(grabber, camera.dma);
    let link = grabber.read(camera.dma, p::LINK_CONFIGURATION_STATUS);
    // The camera has no name yet, and the reader sees which one it is.
    let error = |error| Channels::default().error(error);
    FoundCamera {
        serial: camera.serial,
        model: camera.model,
        connector: driver::connector(camera.port),
        channel: camera.dma as u8,
        link: link.map_err(error),
        state: state.map_err(error),
    }
}

fn state(grabber: &impl FrameGrabber, channel: u32) -> Result<CameraState> {
    let sensor_width = grabber.read(channel, p::SENSOR_WIDTH)? as f64;
    let sensor_height = grabber.read(channel, p::SENSOR_HEIGHT)? as f64;
    let pixels = |parameter, highest| {
        let limits = grabber.limits(channel, parameter)?;
        // The current region takes a part of the sensor away.
        Ok::<_, Error>(SettingRange {
            highest,
            ..range(limits, |pixels: i64| pixels as f64)
        })
    };
    let numbers = |parameter| {
        let limits = grabber.limits(channel, parameter)?;
        Ok::<_, Error>(range(limits, |number: f64| number))
    };
    let ranges = SettingRanges {
        offset_x: pixels(p::OFFSET_X, sensor_width - 1.0)?,
        offset_y: pixels(p::OFFSET_Y, sensor_height - 1.0)?,
        width: pixels(p::WIDTH, sensor_width)?,
        height: pixels(p::HEIGHT, sensor_height)?,
        exposure_time_us: numbers(p::EXPOSURE_TIME)?,
        gain_db: numbers(p::GAIN)?,
        black_level: numbers(p::BLACK_LEVEL)?,
        gamma: numbers(p::GAMMA)?,
        frame_rate_hz: numbers(p::TRIGGER_OUTPUT_FREQUENCY)?,
        pulse_width_us: numbers(p::PULSE_GENERATOR_WIDTH)?,
    };
    Ok(CameraState {
        settings: configuration::read_back(grabber, channel)?,
        limits: driver::limits(grabber, channel)?,
        ranges,
        trigger: TriggerRouting {
            area_trigger_mode: grabber.read(channel, p::AREA_TRIGGER_MODE)?.to_string(),
            link_trigger_source: grabber.read(channel, p::LINK_TRIGGER_SOURCE)?.to_string(),
            trigger_state: grabber.read(channel, p::TRIGGER_STATE)?.to_string(),
            pulse_width_us: grabber.read(channel, p::PULSE_GENERATOR_WIDTH)?,
        },
    })
}

fn range<T: Number>(limits: Limits<T>, number: impl Fn(T) -> f64) -> SettingRange {
    SettingRange {
        lowest: number(limits.min),
        highest: number(limits.max),
        step: limits.increment.map(number),
    }
}
