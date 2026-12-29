//! The settings of the cameras and the board, in the order that they need.

mod neutral;

use neutral::Features;
use std::fmt::Display;

use basler_framegrabber::{
    Camera, Error, Parameter, Result, Value,
    parameter::{self as p, Generator},
};
use cam_recorder_camera_protocol::RequestedCamera;
use cam_recorder_config::{CameraReadback, CameraSettings, Hardware, Readback};
use cam_recorder_model::PixelFormat;

use crate::grabber::{FRONT_CONNECTOR, FrameGrabber, Readable};

/// A camera and the channel that it is connected to.
#[derive(Clone, Copy, Debug)]
pub struct Connected<'a> {
    pub observed: &'a Camera,
    pub request: &'a RequestedCamera,
}

/// Applies all settings to all cameras and to the board, whose generators are
/// stopped, and checks each one.
///
/// Every write is read back at once. Afterwards everything is read again, because a
/// later setting can change an earlier one. The result has the values that were compared then.
pub fn apply(
    grabber: &impl FrameGrabber,
    hardware: &Hardware,
    format: PixelFormat,
    cameras: &[Connected<'_>],
    generator: Generator,
) -> Result<Readback> {
    let features = cameras
        .iter()
        .map(|camera| Features::read(grabber, camera.observed.dma))
        .collect::<Result<Vec<_>>>()?;
    let run = |run| {
        let settings = |channel| Settings {
            grabber,
            channel,
            run,
        };
        let mut applied = Readback {
            frame_rate_hz: hardware.frame_rate_hz,
            pulse_width_us: hardware.pulse_width_us,
            cameras: [].into(),
        };
        for (camera, features) in cameras.iter().zip(&features) {
            let readback =
                settings(camera.observed.dma).camera(format, &camera.request.settings, features)?;
            let hardware_id = camera.observed.serial.clone();
            applied.cameras.insert(hardware_id, readback);
        }
        for camera in cameras {
            let (rate, width) = settings(camera.observed.dma).board_side(hardware, generator)?;
            if Generator::of_channel(camera.observed.dma) == Some(generator) {
                (applied.frame_rate_hz, applied.pulse_width_us) = (rate, width);
            }
        }
        // Without an export this stays at ground, where opening has put it.
        let exported = if hardware.frame_trigger_output_enabled {
            p::FrontOutput::Generator(generator)
        } else {
            p::FrontOutput::Ground
        };
        settings(FRONT_CONNECTOR).set(p::FRONT_OUTPUT_0, exported)?;
        Ok(applied)
    };
    run(Run::Write)?;
    run(Run::Check)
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
    fn camera(
        &self,
        format: PixelFormat,
        settings: &CameraSettings,
        features: &Features,
    ) -> Result<CameraReadback> {
        self.text(p::TRIGGER_SELECTOR, "FrameStart")?;
        self.for_now(p::TRIGGER_MODE, "Off".to_owned())?;
        self.text(p::EXPOSURE_MODE, "Timed")?;
        // Binning changes the coordinates and limits of the requested layout.
        self.binning(features)?;
        // Rewriting even an unchanged layout can delay acquisition. Only
        // skip the entire group after a fresh, exact match. The final pass
        // still checks it after all the other settings have been applied.
        let check = Settings {
            run: Run::Check,
            ..*self
        };
        if matches!(self.run, Run::Check) || check.layout(format, settings).is_err() {
            self.layout(format, settings)?;
        }
        self.text(p::EXPOSURE_AUTO, "Off")?;
        self.text(p::GAIN_AUTO, "Off")?;
        self.processing(features)?;
        // All others must be exactly as requested.
        let applied = CameraSettings {
            exposure_time_us: self.number(p::EXPOSURE_TIME, settings.exposure_time_us)?,
            gain_db: self.number(p::GAIN, settings.gain_db)?,
            black_level: self.number(p::BLACK_LEVEL, settings.black_level)?,
            gamma: self.number(p::GAMMA, settings.gamma)?,
            ..settings.clone()
        };
        self.text(p::TEST_PATTERN, "Off")?;
        self.text(p::TRIGGER_SOURCE, "CxpTrigger0")?;
        self.set(p::ACQUISITION_FRAME_RATE_ENABLE, false)?;
        // The camera has this only for some trigger sources.
        match self.grabber.read(self.channel, p::TRIGGER_ACTIVATION) {
            Ok(_) => self.text(p::TRIGGER_ACTIVATION, "RisingEdge")?,
            Err(Error::Unreadable { .. }) => {}
            Err(error) => return Err(error),
        }
        self.text(p::TRIGGER_MODE, "On")?;
        self.delay(features)?;
        Ok(CameraReadback {
            pixel_format: format,
            settings: applied,
        })
    }

    fn layout(&self, format: PixelFormat, settings: &CameraSettings) -> Result<()> {
        let [x, y, width, height] = settings.readout_region.to_array();
        // Reversing moves the offsets, and an offset limits the size.
        self.set(p::REVERSE_X, settings.reverse_horizontal)?;
        self.set(p::REVERSE_Y, settings.reverse_vertical)?;
        self.for_now(p::OFFSET_X, 0)?;
        self.for_now(p::OFFSET_Y, 0)?;
        self.set(p::WIDTH, pixels(width))?;
        self.set(p::HEIGHT, pixels(height))?;
        self.set(p::OFFSET_X, pixels(x))?;
        self.set(p::OFFSET_Y, pixels(y))?;
        self.set(p::PIXEL_FORMAT, of_library(format))
    }

    /// The board's side of one camera. All cameras listen to the same `generator`. Returns the
    /// rate and the pulse width of the one of this channel.
    fn board_side(&self, hardware: &Hardware, generator: Generator) -> Result<(f64, f64)> {
        self.set(p::TRIGGER_STATE, p::TriggerState::SyncStop)?;
        self.set(p::AREA_TRIGGER_MODE, p::AreaTriggerMode::Generator)?;
        let timing = (
            self.number(p::TRIGGER_OUTPUT_FREQUENCY, hardware.frame_rate_hz)?,
            self.number(p::PULSE_GENERATOR_WIDTH, hardware.pulse_width_us)?,
        );
        self.set(p::LINK_TRIGGER_SOURCE, p::LinkTriggerSource(generator))?;
        self.set(
            p::TRIGGER_OUT_STATISTICS_SOURCE,
            p::StatisticsSource::PulseGenerator0,
        )?;
        self.set(p::OVERFLOW_EVENT_SELECT, p::OverflowEvents::IncompleteLost)?;
        Ok(timing)
    }

    fn set<T>(&self, parameter: Parameter<T>, value: T) -> Result<()>
    where
        T: Readable + Display,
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

    /// Returns the value that was compared.
    fn number(&self, parameter: Parameter<f64>, value: f64) -> Result<f64> {
        match self.run {
            Run::Write => {
                self.grabber.write(self.channel, parameter, value)?;
                Ok(value)
            }
            Run::Check => {
                let actual = self.grabber.read(self.channel, parameter)?;
                let accepted = match parameter.tolerance() {
                    Some(tolerance) => tolerance.accepts(value, actual),
                    None => value == actual,
                };
                if accepted {
                    return Ok(actual);
                }
                Err(self.differs(parameter, Value::Float(value), Value::Float(actual)))
            }
        }
    }

    /// Writes a value that a later step replaces.
    fn for_now<T: Readable>(&self, parameter: Parameter<T>, value: T) -> Result<()> {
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

/// A number that is too large for the camera is refused by it.
fn pixels(count: u64) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

pub fn of_library(format: PixelFormat) -> p::PixelFormat {
    match format {
        PixelFormat::Mono8 => p::PixelFormat::Mono8,
        PixelFormat::Mono10 => p::PixelFormat::Mono10,
        PixelFormat::Mono12 => p::PixelFormat::Mono12,
    }
}
