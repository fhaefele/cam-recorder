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
    grabber::{FrameGrabber, Readable, on_channels},
};

// Leave time in the ten-second search for the other three cameras and the board.
// An SDK call already in progress cannot be interrupted here.
const PER_CAMERA: Duration = Duration::from_secs(2);

/// The port scan precedes GenICam connection. Leave unrequested facts unavailable.
pub fn identities(grabber: &impl FrameGrabber, mut cameras: Vec<Camera>) -> Inventory {
    cameras.sort_by_key(|camera| camera.port);
    let unread = || CameraError::NotPossibleNow("only camera identities requested".into());
    Inventory {
        board: grabber.board(),
        connection: None,
        front_reference_high: Err(unread()),
        cameras: cameras
            .into_iter()
            .map(|camera| FoundCamera {
                connector: driver::connector(camera.port),
                channel: camera.dma as u8,
                link: Err(unread()),
                state: Err(unread()),
                serial: camera.serial,
                model: camera.model,
            })
            .collect(),
    }
}

pub fn inventory(grabber: &impl FrameGrabber, connection: Option<BoardConnection>) -> Inventory {
    inventory_at(grabber, connection, |_| Instant::now())
}

pub fn inventory_at(
    grabber: &impl FrameGrabber,
    connection: Option<BoardConnection>,
    now: impl Fn(u32) -> Instant + Sync,
) -> Inventory {
    let mut cameras = grabber.cameras();
    cameras.sort_by_key(|camera| camera.port);
    let board = grabber.board();
    // Read each camera in its own order, with a fresh budget when the
    // worker starts. The board remains open until all readers have joined.
    let cameras = on_channels(cameras.iter(), |camera| {
        found(grabber, camera.clone(), &|| now(camera.dma))
    });
    Inventory {
        board,
        connection,
        front_reference_high: driver::front_reference_high(grabber, &error::Channels::default()),
        cameras,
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
        let transfer_clock_hz = self.before_read().and_then(|()| {
            self.grabber
                .clock_hz(self.camera.dma)
                .map_err(|error| self.error(error))
        });
        let offset_x = self.pixels(p::OFFSET_X);
        let offset_y = self.pixels(p::OFFSET_Y);
        let width = self.pixels(p::WIDTH);
        self.unanswered = offset_x.is_err() && offset_y.is_err() && width.is_err();
        let height = self.pixels(p::HEIGHT);
        let pixel_format = self.name(p::PIXEL_FORMAT);
        let exposure_time_us = self.read(p::EXPOSURE_TIME);
        let gain_db = self.read(p::GAIN);
        let black_level = self.read(p::BLACK_LEVEL);
        let gamma = self.read(p::GAMMA);
        let reverse_horizontal = self.read(p::REVERSE_X);
        let reverse_vertical = self.read(p::REVERSE_Y);
        let limits = driver::limits(&exposure_time_us, |parameter| self.read(parameter));
        let pixel_formats = self.pixel_formats();
        let (x_range, width_range) =
            self.pixel_ranges(p::WIDTH_MAX, (p::OFFSET_X, &offset_x), (p::WIDTH, &width));
        let (y_range, height_range) = self.pixel_ranges(
            p::HEIGHT_MAX,
            (p::OFFSET_Y, &offset_y),
            (p::HEIGHT, &height),
        );
        CameraState {
            transfer_clock_hz,
            pixel_formats,
            limits,
            ranges: SettingRanges {
                offset_x: x_range,
                offset_y: y_range,
                width: width_range,
                height: height_range,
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
            settings: CurrentSettings {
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
                // A slow diagnostic read must not consume the time needed for required settings.
                acquisition_frame_rate_enable: self.read(p::ACQUISITION_FRAME_RATE_ENABLE),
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
    fn pixel_ranges(
        &self,
        maximum: Parameter<i64, p::ReadOnly>,
        (offset, start): (Parameter<i64>, &Fact<u64>),
        (size, length): (Parameter<i64>, &Fact<u64>),
    ) -> (Fact<SettingRange>, Fact<SettingRange>) {
        let reject = |error: CameraError| (Err(error.clone()), Err(error));
        let extent = match self.pixels(maximum) {
            Ok(extent) => extent,
            Err(error) => return reject(error),
        };
        let offset = self.limits(offset, |pixels| pixels as f64);
        let size = self.limits(size, |pixels| pixels as f64);
        // Even when a current value is missing, its minimum must fit.
        let required = |value: &Fact<u64>, range: &Fact<SettingRange>| {
            let lowest = range.as_ref().map_or(0, |range| range.lowest as u64);
            value.as_ref().copied().unwrap_or(0).max(lowest)
        };
        let minimum = required(start, &offset).saturating_add(required(length, &size).max(1));
        let reason = if extent < minimum {
            format!("the current region needs at least {minimum} pixels")
        } else if extent >= 1 << f64::MANTISSA_DIGITS {
            // Comparing the end of a region must distinguish even one pixel beyond it.
            "too large to check the end of a region exactly".to_owned()
        } else {
            let offset = offset.map(|range| SettingRange {
                highest: (extent - 1) as f64,
                ..range
            });
            let size = size.map(|range| SettingRange {
                highest: extent as f64,
                ..range
            });
            return (offset, size);
        };
        let (name, serial) = (maximum.name(), &self.camera.serial);
        reject(CameraError::failed(format_args!(
            "camera {serial} reports {name} {extent}, {reason}"
        )))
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
