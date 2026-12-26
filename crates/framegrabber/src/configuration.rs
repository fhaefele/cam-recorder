//! The settings of the cameras and the board, in the order that they need.

use std::fmt::Display;

use basler_framegrabber::{
    Error, Parameter, Result, Value,
    parameter::{self as p, Generator, Setting},
};
use cam_recorder_camera_protocol::RequestedCamera;
use cam_recorder_config::{CameraReadback, CameraSettings, Hardware};
use cam_recorder_model::{PixelFormat, ReadoutRegion};

use crate::grabber::{FRONT_CONNECTOR, FrameGrabber};

/// A camera and the channel that it is connected to.
#[derive(Clone, Copy, Debug)]
pub struct Connected<'a> {
    pub channel: u32,
    pub request: &'a RequestedCamera,
}

/// Applies all settings to all cameras and to the board, whose generators are
/// stopped, and checks each one.
///
/// Every write is read back at once. Afterwards everything is read again, because a
/// later setting can change an earlier one.
pub fn apply(
    grabber: &impl FrameGrabber,
    hardware: &Hardware,
    format: PixelFormat,
    cameras: &[Connected<'_>],
    generator: Generator,
) -> Result<()> {
    for run in [Run::Write, Run::Check] {
        let settings = |channel| Settings {
            grabber,
            channel,
            run,
        };
        for camera in cameras {
            settings(camera.channel).camera(format, &camera.request.settings)?;
        }
        for camera in cameras {
            settings(camera.channel).board_side(hardware, generator)?;
        }
        // Without an export this stays at ground, where opening has put it.
        let exported = if hardware.frame_trigger_output_enabled {
            p::FrontOutput::Generator(generator)
        } else {
            p::FrontOutput::Ground
        };
        settings(FRONT_CONNECTOR).set(p::FRONT_OUTPUT_0, exported)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Run {
    Write,
    Check,
}

struct Settings<'a, G> {
    grabber: &'a G,
    channel: u32,
    run: Run,
}

impl<G: FrameGrabber> Settings<'_, G> {
    fn camera(&self, format: PixelFormat, settings: &CameraSettings) -> Result<()> {
        let [x, y, width, height] = settings.readout_region.to_array();
        self.text(p::TRIGGER_SELECTOR, "FrameStart")?;
        self.for_now(p::TRIGGER_MODE, "Off".to_owned())?;
        self.text(p::EXPOSURE_MODE, "Timed")?;
        // Reversing moves the offsets, and an offset limits the size.
        self.set(p::REVERSE_X, settings.reverse_horizontal)?;
        self.set(p::REVERSE_Y, settings.reverse_vertical)?;
        self.for_now(p::OFFSET_X, 0)?;
        self.for_now(p::OFFSET_Y, 0)?;
        self.set(p::WIDTH, pixels(width))?;
        self.set(p::HEIGHT, pixels(height))?;
        self.set(p::OFFSET_X, pixels(x))?;
        self.set(p::OFFSET_Y, pixels(y))?;
        self.set(p::PIXEL_FORMAT, of_library(format))?;
        self.text(p::EXPOSURE_AUTO, "Off")?;
        self.text(p::GAIN_AUTO, "Off")?;
        self.number(p::EXPOSURE_TIME, settings.exposure_time_us)?;
        self.number(p::GAIN, settings.gain_db)?;
        self.number(p::BLACK_LEVEL, settings.black_level)?;
        self.number(p::GAMMA, settings.gamma)?;
        self.text(p::TEST_PATTERN, "Off")?;
        self.text(p::TRIGGER_SOURCE, "CxpTrigger0")?;
        self.set(p::ACQUISITION_FRAME_RATE_ENABLE, false)?;
        // The camera has this only for some trigger sources.
        match self.grabber.read(self.channel, p::TRIGGER_ACTIVATION) {
            Ok(_) => self.text(p::TRIGGER_ACTIVATION, "RisingEdge")?,
            Err(Error::Unreadable { .. }) => {}
            Err(error) => return Err(error),
        }
        self.text(p::TRIGGER_MODE, "On")
    }

    /// The board's side of one camera. All cameras listen to the same `generator`.
    fn board_side(&self, hardware: &Hardware, generator: Generator) -> Result<()> {
        self.set(p::TRIGGER_STATE, p::TriggerState::SyncStop)?;
        self.set(p::AREA_TRIGGER_MODE, p::AreaTriggerMode::Generator)?;
        self.number(p::TRIGGER_OUTPUT_FREQUENCY, hardware.frame_rate_hz)?;
        self.number(p::PULSE_GENERATOR_WIDTH, hardware.pulse_width_us)?;
        self.set(p::LINK_TRIGGER_SOURCE, p::LinkTriggerSource(generator))?;
        self.set(
            p::TRIGGER_OUT_STATISTICS_SOURCE,
            p::StatisticsSource::PulseGenerator0,
        )?;
        self.set(p::OVERFLOW_EVENT_SELECT, p::OverflowEvents::IncompleteLost)
    }

    fn set<T>(&self, parameter: Parameter<T>, value: T) -> Result<()>
    where
        T: Setting + Display + 'static,
        T::Reading: PartialEq<T> + Display,
    {
        match self.run {
            Run::Write => self.grabber.write(self.channel, parameter, value),
            Run::Check => {
                let actual = self.grabber.read(self.channel, parameter)?;
                if actual == value {
                    return Ok(());
                }
                let shown = Value::Text(actual.to_string());
                Err(self.differs(parameter, Value::Text(value.to_string()), shown))
            }
        }
    }

    fn text(&self, parameter: Parameter<String>, value: &str) -> Result<()> {
        self.set(parameter, value.to_owned())
    }

    fn number(&self, parameter: Parameter<f64>, value: f64) -> Result<()> {
        match self.run {
            Run::Write => self.grabber.write(self.channel, parameter, value),
            Run::Check => {
                let actual = self.grabber.read(self.channel, parameter)?;
                let accepted = match parameter.tolerance() {
                    Some(tolerance) => tolerance.accepts(value, actual),
                    None => value == actual,
                };
                if accepted {
                    return Ok(());
                }
                Err(self.differs(parameter, Value::Float(value), Value::Float(actual)))
            }
        }
    }

    /// Writes a value that a later step replaces.
    fn for_now<T: Setting + 'static>(&self, parameter: Parameter<T>, value: T) -> Result<()> {
        match self.run {
            Run::Write => self.grabber.write(self.channel, parameter, value),
            Run::Check => Ok(()),
        }
    }

    fn differs<T>(&self, parameter: Parameter<T>, requested: Value, actual: Value) -> Error {
        Error::Readback {
            channel: self.channel,
            parameter: parameter.name(),
            requested,
            actual,
            tolerance: parameter.tolerance(),
        }
    }
}

/// The settings in effect, or the reason why they cannot describe a recording.
pub fn read_back(
    grabber: &impl FrameGrabber,
    channel: u32,
) -> Result<std::result::Result<CameraReadback, String>> {
    let read = |parameter| grabber.read(channel, parameter);
    let [x, y, width, height] = [
        read(p::OFFSET_X)?,
        read(p::OFFSET_Y)?,
        read(p::WIDTH)?,
        read(p::HEIGHT)?,
    ]
    .map(|pixels| u64::try_from(pixels).unwrap_or(0));
    let format = grabber.read(channel, p::PIXEL_FORMAT)?;
    let settings = |readout_region| {
        Ok(CameraSettings {
            readout_region,
            exposure_time_us: grabber.read(channel, p::EXPOSURE_TIME)?,
            gain_db: grabber.read(channel, p::GAIN)?,
            black_level: grabber.read(channel, p::BLACK_LEVEL)?,
            gamma: grabber.read(channel, p::GAMMA)?,
            reverse_horizontal: grabber.read(channel, p::REVERSE_X)?,
            reverse_vertical: grabber.read(channel, p::REVERSE_Y)?,
        })
    };
    let region = match ReadoutRegion::new(x, y, width, height) {
        Ok(region) => region,
        Err(error) => return Ok(Err(error.to_string())),
    };
    let Some(pixel_format) = format.clone().known().map(of_model) else {
        return Ok(Err(format!("pixel format {format} is not supported")));
    };
    Ok(Ok(CameraReadback {
        pixel_format,
        settings: settings(region)?,
    }))
}

/// A number that is too large for the camera is refused by it.
fn pixels(count: u64) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

fn of_library(format: PixelFormat) -> p::PixelFormat {
    match format {
        PixelFormat::Mono8 => p::PixelFormat::Mono8,
        PixelFormat::Mono10 => p::PixelFormat::Mono10,
        PixelFormat::Mono12 => p::PixelFormat::Mono12,
    }
}

fn of_model(format: p::PixelFormat) -> PixelFormat {
    match format {
        p::PixelFormat::Mono8 => PixelFormat::Mono8,
        p::PixelFormat::Mono10 => PixelFormat::Mono10,
        p::PixelFormat::Mono12 => PixelFormat::Mono12,
    }
}
