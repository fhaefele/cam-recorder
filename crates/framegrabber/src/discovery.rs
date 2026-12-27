//! Looking at the board and its cameras. No setting is written here.

use basler_framegrabber::{
    Camera, Error, Parameter,
    parameter::{self as p, Number},
};
use cam_recorder_camera_protocol::{
    BoardConnection, CameraError, CameraState, CurrentSettings, Fact, FoundCamera, Inventory,
    SettingRange, SettingRanges, TriggerRouting,
};

use cam_recorder_model::PixelFormat;
use roxmltree::{Document, Node};

use crate::{
    driver, error,
    grabber::{FrameGrabber, Readable},
};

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
    let reader = Reader {
        grabber,
        camera: &camera,
    };
    let (link, state) = (reader.read(p::LINK_CONFIGURATION_STATUS), reader.state());
    FoundCamera {
        connector: driver::connector(camera.port),
        channel: camera.dma as u8,
        link,
        state,
        serial: camera.serial,
        model: camera.model,
    }
}

/// Reads one camera and its channel.
struct Reader<'a, G> {
    grabber: &'a G,
    camera: &'a Camera,
}

impl<G: FrameGrabber> Reader<'_, G> {
    fn state(&self) -> Fact<CameraState> {
        // Every camera has a width. Without an answer to this, each of the many others could
        // take until its time limit, and the search has only a short time for all cameras.
        let width = self.pixels(p::WIDTH)?;
        let settings = CurrentSettings {
            offset_x: self.pixels(p::OFFSET_X),
            offset_y: self.pixels(p::OFFSET_Y),
            width: Ok(width),
            height: self.pixels(p::HEIGHT),
            pixel_format: self.name(p::PIXEL_FORMAT),
            exposure_time_us: self.read(p::EXPOSURE_TIME),
            gain_db: self.read(p::GAIN),
            black_level: self.read(p::BLACK_LEVEL),
            gamma: self.read(p::GAMMA),
            reverse_horizontal: self.read(p::REVERSE_X),
            reverse_vertical: self.read(p::REVERSE_Y),
        };
        let limits = settings.exposure_time_us.clone().and_then(|exposure_us| {
            driver::limits(self.grabber, self.camera.dma, exposure_us)
                .map_err(|error| self.error(error))
        });
        let sensor_width = self.read(p::SENSOR_WIDTH);
        let sensor_height = self.read(p::SENSOR_HEIGHT);
        Ok(CameraState {
            settings,
            pixel_formats: self.pixel_formats(),
            limits,
            ranges: SettingRanges {
                offset_x: self.pixel_range(p::OFFSET_X, &sensor_width, 1),
                offset_y: self.pixel_range(p::OFFSET_Y, &sensor_height, 1),
                width: self.pixel_range(p::WIDTH, &sensor_width, 0),
                height: self.pixel_range(p::HEIGHT, &sensor_height, 0),
                exposure_time_us: self.range(p::EXPOSURE_TIME),
                gain_db: self.range(p::GAIN),
                black_level: self.range(p::BLACK_LEVEL),
                gamma: self.range(p::GAMMA),
                frame_rate_hz: self.range(p::TRIGGER_OUTPUT_FREQUENCY),
                pulse_width_us: self.range(p::PULSE_GENERATOR_WIDTH),
            },
            trigger: TriggerRouting {
                area_trigger_mode: self.name(p::AREA_TRIGGER_MODE),
                link_trigger_source: self.name(p::LINK_TRIGGER_SOURCE),
                trigger_state: self.name(p::TRIGGER_STATE),
                pulse_width_us: self.read(p::PULSE_GENERATOR_WIDTH),
            },
        })
    }

    fn pixel_formats(&self) -> Fact<Vec<PixelFormat>> {
        let xml = self.grabber.camera_xml(self.camera.dma);
        let xml = xml.map_err(|error| self.error(error))?;
        described_formats(&xml).map_err(|error| {
            let serial = &self.camera.serial;
            CameraError::failed(format_args!(
                "cannot use the description of camera {serial}: {error}"
            ))
        })
    }

    fn error(&self, error: Error) -> CameraError {
        error::of_found(self.camera, error)
    }

    fn read<T: Readable, A>(&self, parameter: Parameter<T, A>) -> Fact<T::Reading> {
        let value = self.grabber.read(self.camera.dma, parameter);
        value.map_err(|error| self.error(error))
    }

    fn name<T: Readable<Reading: ToString>>(&self, parameter: Parameter<T>) -> Fact<String> {
        self.read(parameter).map(|value| value.to_string())
    }

    fn pixels(&self, parameter: Parameter<i64>) -> Fact<u64> {
        let pixels = self.read(parameter)?;
        u64::try_from(pixels).map_err(|_| {
            let (name, serial) = (parameter.name(), &self.camera.serial);
            CameraError::failed(format_args!("camera {serial} reports the {name} {pixels}"))
        })
    }

    fn range(&self, parameter: Parameter<f64>) -> Fact<SettingRange> {
        self.limits(parameter, |number| number)
    }

    /// The current region takes a part of the sensor away from the highest value, so it comes
    /// from the size of the sensor.
    fn pixel_range(
        &self,
        parameter: Parameter<i64>,
        sensor: &Fact<i64>,
        less: i64,
    ) -> Fact<SettingRange> {
        let highest = (sensor.clone()? - less) as f64;
        let range = self.limits(parameter, |pixels| pixels as f64)?;
        Ok(SettingRange { highest, ..range })
    }

    fn limits<T: Number + 'static>(
        &self,
        parameter: Parameter<T>,
        number: impl Fn(T) -> f64,
    ) -> Fact<SettingRange> {
        let limits = self.grabber.limits(self.camera.dma, parameter);
        let limits = limits.map_err(|error| self.error(error))?;
        Ok(SettingRange {
            lowest: number(limits.min),
            highest: number(limits.max),
            step: limits.increment.map(number),
            tolerance: parameter
                .tolerance()
                .map_or(0.0, |allowed| allowed.absolute),
        })
    }
}

/// The formats of a description that a recording can have.
fn described_formats(xml: &[u8]) -> Result<Vec<PixelFormat>, Box<dyn std::error::Error>> {
    let document = Document::parse(std::str::from_utf8(xml)?)?;
    let is_format = |node: &Node<'_, '_>| {
        node.has_tag_name("Enumeration") && node.attribute("Name") == Some("PixelFormat")
    };
    let setting = document.descendants().find(is_format);
    let setting = setting.ok_or("it has no pixel format")?;
    let is_offered = |format: &PixelFormat| {
        setting.children().any(|entry| {
            entry.has_tag_name("EnumEntry") && entry.attribute("Name") == Some(format.name())
        })
    };
    Ok(PixelFormat::ALL.into_iter().filter(is_offered).collect())
}
