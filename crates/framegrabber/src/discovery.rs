//! Looking at the board and its cameras. No setting is written here.

use std::time::{Duration, Instant};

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

// Leave time in the ten-second search for the other three cameras and the board.
// An SDK call already in progress cannot be interrupted here.
const PER_CAMERA: Duration = Duration::from_secs(2);

pub fn inventory(grabber: &impl FrameGrabber, connection: Option<BoardConnection>) -> Inventory {
    inventory_at(grabber, connection, Instant::now)
}

pub fn inventory_at(
    grabber: &impl FrameGrabber,
    connection: Option<BoardConnection>,
    now: impl Fn() -> Instant,
) -> Inventory {
    let mut cameras = grabber.cameras();
    cameras.sort_by_key(|camera| camera.port);
    let cameras = cameras
        .into_iter()
        .map(|camera| found(grabber, camera, &now));
    Inventory {
        board: grabber.board(),
        connection,
        cameras: cameras.collect(),
    }
}

fn found(grabber: &impl FrameGrabber, camera: Camera, now: &dyn Fn() -> Instant) -> FoundCamera {
    let reader = Reader {
        grabber,
        camera: &camera,
        deadline: now() + PER_CAMERA,
        now,
        unanswered: false,
    };
    let (link, state) = (reader.read(p::LINK_CONFIGURATION_STATUS), reader.state());
    FoundCamera {
        connector: driver::connector(camera.port),
        channel: camera.dma as u8,
        link,
        state: Ok(state),
        serial: camera.serial,
        model: camera.model,
    }
}

/// Reads one camera and its channel.
struct Reader<'a, G> {
    grabber: &'a G,
    camera: &'a Camera,
    deadline: Instant,
    now: &'a dyn Fn() -> Instant,
    unanswered: bool,
}

impl<G: FrameGrabber> Reader<'_, G> {
    fn state(mut self) -> CameraState {
        let offset_x = self.pixels(p::OFFSET_X);
        let offset_y = self.pixels(p::OFFSET_Y);
        let width = self.pixels(p::WIDTH);
        self.unanswered = offset_x.is_err() && offset_y.is_err() && width.is_err();
        let settings = CurrentSettings {
            offset_x,
            offset_y,
            width,
            height: self.pixels(p::HEIGHT),
            pixel_format: self.name(p::PIXEL_FORMAT),
            exposure_time_us: self.read(p::EXPOSURE_TIME),
            gain_db: self.read(p::GAIN),
            black_level: self.read(p::BLACK_LEVEL),
            gamma: self.read(p::GAMMA),
            reverse_horizontal: self.read(p::REVERSE_X),
            reverse_vertical: self.read(p::REVERSE_Y),
        };
        let limits = driver::limits(&settings.exposure_time_us, |parameter| self.read(parameter));
        let max_width = self.image_extent(p::WIDTH_MAX, &settings.offset_x, &settings.width);
        let max_height = self.image_extent(p::HEIGHT_MAX, &settings.offset_y, &settings.height);
        CameraState {
            settings,
            pixel_formats: self.pixel_formats(),
            limits,
            ranges: SettingRanges {
                offset_x: self.pixel_range(p::OFFSET_X, &max_width, 1),
                offset_y: self.pixel_range(p::OFFSET_Y, &max_height, 1),
                width: self.pixel_range(p::WIDTH, &max_width, 0),
                height: self.pixel_range(p::HEIGHT, &max_height, 0),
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
        }
    }

    fn before_read(&self) -> Fact<()> {
        if (self.now)() >= self.deadline {
            Err(CameraError::failed(
                "not read because the camera answers too slowly",
            ))
        } else if self.unanswered {
            Err(CameraError::failed(
                "not read because the first three camera settings were unreadable",
            ))
        } else {
            Ok(())
        }
    }

    fn pixel_formats(&self) -> Fact<Vec<PixelFormat>> {
        self.before_read()?;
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
        self.before_read()?;
        let value = self.grabber.read(self.camera.dma, parameter);
        value.map_err(|error| self.error(error))
    }

    fn name<T: Readable<Reading: ToString>>(&self, parameter: Parameter<T>) -> Fact<String> {
        self.read(parameter).map(|value| value.to_string())
    }

    fn pixels<A>(&self, parameter: Parameter<i64, A>) -> Fact<u64> {
        let pixels = self.read(parameter)?;
        u64::try_from(pixels).map_err(|_| {
            let (name, serial) = (parameter.name(), &self.camera.serial);
            CameraError::failed(format_args!("camera {serial} reports the {name} {pixels}"))
        })
    }

    fn range(&self, parameter: Parameter<f64>) -> Fact<SettingRange> {
        self.limits(parameter, |number| number)
    }

    /// WidthMax and HeightMax account for binning and include the current offsets.
    /// The limits of Width and Height alone exclude those offsets.
    fn image_extent(
        &self,
        parameter: Parameter<i64, p::ReadOnly>,
        offset: &Fact<u64>,
        size: &Fact<u64>,
    ) -> Fact<u64> {
        let extent = self.pixels(parameter)?;
        // Use only what is known of the current region. It needs at least one pixel.
        let start = offset.as_ref().copied().unwrap_or(0);
        let minimum = start.saturating_add(size.as_ref().copied().unwrap_or(1).max(1));
        let reason = if extent < minimum {
            format!("the current region needs at least {minimum} pixels")
        } else if extent > 1 << f64::MANTISSA_DIGITS {
            // SettingRange must distinguish every pixel, including the last offset.
            "too large to express the offset range exactly".to_owned()
        } else {
            return Ok(extent);
        };
        let (name, serial) = (parameter.name(), &self.camera.serial);
        Err(CameraError::failed(format_args!(
            "camera {serial} reports {name} {extent}, {reason}"
        )))
    }

    fn pixel_range(
        &self,
        parameter: Parameter<i64>,
        extent: &Fact<u64>,
        less: u64,
    ) -> Fact<SettingRange> {
        let highest = (extent.clone()? - less) as f64;
        let range = self.limits(parameter, |pixels| pixels as f64)?;
        Ok(SettingRange { highest, ..range })
    }

    fn limits<T: Number + 'static>(
        &self,
        parameter: Parameter<T>,
        number: impl Fn(T) -> f64,
    ) -> Fact<SettingRange> {
        self.before_read()?;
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
