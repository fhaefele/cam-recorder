//! Opening the board, setting everything up, and giving it back.

use std::time::{Duration, Instant};

use basler_framegrabber::{
    Camera, Error, ImageLayout, OpenFailure as NotOpened, OutputState, Parameter,
    parameter::{
        FRONT_INPUTS, FRONT_OUTPUT_0, FRONT_OUTPUT_1, FrontOutput, Generator,
        LINK_CONFIGURATION_STATUS, RESULTING_ACQUISITION_FRAME_RATE, RESULTING_TRANSFER_FRAME_RATE,
        ReadOnly, SENSOR_READOUT_TIME, TRIGGER_STATE, TriggerState,
    },
};
use cam_recorder_camera_process::{CameraDriver, OpenFailure, SHORT_RUN_LIMIT};
use cam_recorder_camera_protocol::{
    BoardConnection, CameraError, CameraFacts, CameraLimits, Discovery, Fact, Inventory,
    OpenRefusal, OpenRequest, Opened, ReleaseReport, RequestedCamera, TRANSFER_CLOCK_HZ,
    board_serial, check_camera_model, driver_buffers,
};
use cam_recorder_config::{CameraReadback, Hardware, TimingLimit};
use cam_recorder_images::ImageShape;
use cam_recorder_model::CameraName;

use crate::{
    cameras::{Buffers, RealCameras},
    configuration::{self, Connected},
    discovery,
    error::Channels,
    gpio_bank::{self, GpioBank},
    grabber::{FRONT_CONNECTOR, FrameGrabber, Installation},
};

/// The part of an opening that the library does. With two cameras it takes about 2 s.
const BOARD_AND_CAMERAS: Duration = Duration::from_secs(10);
/// What a search or a cleanup keeps of its time to report, after the board was given back and
/// the bank was read. Without that the process would end itself, and the cameras that it has
/// found would be lost.
const REPORTING: Duration = Duration::from_secs(1);
/// The board that the library opens, as the number for the vendor's tool. A cleanup and a
/// discovery have no settings that could name it.
const OPENED_BOARD: u64 = 0;
/// Front input 1 is wired high, so that the acknowledgement can follow it.
pub const HIGH_REFERENCE: u32 = 1 << 1;

pub struct Driver<I> {
    installation: I,
}

impl<I> Driver<I> {
    pub fn new(installation: I) -> Self {
        Self { installation }
    }
}

/// The board and the result of the only bank check, made before opening it.
pub struct Survey<I: Installation> {
    driver: Driver<I>,
    grabber: I::Grabber,
    bank: Result<(), CameraError>,
}

impl<I: Installation> CameraDriver for Driver<I> {
    type Cameras = RealCameras<I::Grabber>;
    type Survey = Survey<I>;

    const LONGEST_OPENING: Duration = BOARD_AND_CAMERAS.saturating_add(gpio_bank::LONGEST_READ);

    fn open(self, request: &OpenRequest) -> Result<(Self::Cameras, Opened), OpenFailure> {
        let Hardware {
            pulse_width_us,
            frame_rate_hz,
            ..
        } = request.hardware;
        check_pulse(pulse_width_us, frame_rate_hz).map_err(|error| OpenFailure {
            error,
            readback: None,
            released: None,
        })?;
        let board = board_serial(&request.hardware.board_serial);
        let cameras = request.cameras.values();
        let serials: Vec<_> = cameras.map(|camera| camera.hardware_id.clone()).collect();
        Self::configure(self.connect(Some(&board), &serials)?, request)
    }

    fn survey(self) -> Result<(Self::Survey, Inventory), OpenFailure> {
        let connection = self.installation.connection().ok();
        // Ground the actual board and show the recorder every connected camera,
        // even if the configured board or cameras are missing.
        let board = self.connect(None, &[])?;
        if let Err(error) = board.bank.clone() {
            return Err(OpenFailure {
                error,
                readback: None,
                released: Some(Box::new(Self::close_survey(board))),
            });
        }
        let inventory = discovery::inventory(&board.grabber, connection);
        Ok((board, inventory))
    }

    fn close_survey(board: Self::Survey) -> ReleaseReport {
        judged(give_back(board.grabber, &Channels::default()), board.bank)
    }

    fn configure(
        board: Self::Survey,
        request: &OpenRequest,
    ) -> Result<(Self::Cameras, Opened), OpenFailure> {
        let Survey {
            driver,
            grabber,
            bank,
        } = board;
        let channels = Channels::new(&grabber, request);
        match driver.set_up(&grabber, &channels, request, &bank) {
            Ok((opened, generator, buffers)) => {
                let period = Duration::from_nanos((1e9 / opened.applied.frame_rate_hz) as u64);
                let cameras = RealCameras::new(grabber, channels, generator, buffers, period);
                Ok((cameras, opened))
            }
            Err(OpenRefusal { error, readback }) => Err(OpenFailure {
                error,
                readback,
                released: Some(Box::new(judged(give_back(grabber, &channels), bank))),
            }),
        }
    }

    fn discover(self) -> Discovery {
        // Not knowing it is no reason to hide the cameras.
        let connection = self.installation.connection().ok();
        self.search(|installation| {
            let grabber = installation.open_parallel(None, &[])?;
            let found = discovery::inventory(&grabber, connection);
            Ok((grabber, found))
        })
    }

    fn identities(self) -> Discovery {
        self.search(|installation| {
            let (grabber, cameras) = installation.scan()?;
            let found = discovery::identities(&grabber, cameras);
            Ok((grabber, found))
        })
    }

    fn clean_up(self) -> ReleaseReport {
        let begin = Instant::now();
        match self.installation.open_for_cleanup() {
            Ok(grabber) => {
                // Nothing comes before this, because the outputs may be on.
                let report = give_back(grabber, &Channels::default());
                self.after_close(report, begin)
            }
            Err(failure) => {
                let failure = not_opened(failure, |released, cause| {
                    // Cleanup has no separate field for the opening error.
                    self.bank_after(begin, released)
                        .map_err(|bank| CameraError::failed(format_args!("{bank}. {cause}")))
                });
                let unknown = || Err(failure.error.clone());
                failure.released.map_or_else(
                    || ReleaseReport {
                        triggers_stopped: unknown(),
                        acknowledgement_low: unknown(),
                        released: unknown(),
                    },
                    |report| *report,
                )
            }
        }
    }
}

impl<I: Installation> Driver<I> {
    fn search(
        self,
        look: impl FnOnce(&I) -> Result<(I::Grabber, Inventory), NotOpened>,
    ) -> Discovery {
        let begin = Instant::now();
        match look(&self.installation) {
            Ok((grabber, inventory)) => {
                let report = give_back(grabber, &Channels::default());
                Discovery {
                    found: Ok(inventory),
                    released: Some(self.after_close(report, begin)),
                }
            }
            Err(failure) => {
                let failure = not_opened(failure, |released, _| self.bank_after(begin, released));
                Discovery {
                    found: Err(failure.error),
                    released: failure.released.map(|report| *report),
                }
            }
        }
    }

    fn connect(
        self,
        expected: Option<&str>,
        required: &[String],
    ) -> Result<Survey<I>, OpenFailure> {
        let bank = self.check_bank(OPENED_BOARD, gpio_bank::LONGEST_READ);
        // This stops the generators and puts both outputs to ground before it searches
        // the cameras. It is done with a wrong or unknown bank as well, because an earlier
        // process may have left an output on.
        let opened = self.installation.open_parallel(expected, required);
        let grabber = opened.map_err(|failure| not_opened(failure, |_, _| bank.clone()))?;
        Ok(Survey {
            driver: self,
            grabber,
            bank,
        })
    }

    /// Returns the generator channel and the DMA buffers for these settings.
    fn set_up(
        &self,
        grabber: &I::Grabber,
        channels: &Channels,
        request: &OpenRequest,
        bank: &Result<(), CameraError>,
    ) -> Result<(Opened, u32, Buffers), OpenRefusal> {
        let library = |error| channels.error(error);
        // Discovery opens without a selection. Check the actual board and
        // cameras before applying anything, even if the recorder approved them.
        let board = grabber.board();
        let hardware = &request.hardware;
        let expected = board_serial(&hardware.board_serial);
        if !board.serial.eq_ignore_ascii_case(&expected) {
            return Err(library(Error::UnexpectedBoard {
                expected,
                found: board.serial,
            })
            .into());
        }
        if request.front_gpio_board_index != OPENED_BOARD {
            return Err(
                CameraError::failed("recording.acknowledgement_board_index must be 0").into(),
            );
        }
        check_pulse(hardware.pulse_width_us, hardware.frame_rate_hz)?;
        let found = grabber.cameras();
        let cameras = connected(&found, request)?;
        for (_, connected) in &cameras {
            let channel = connected.observed.dma;
            grabber
                .write(channel, TRIGGER_STATE, TriggerState::SyncStop)
                .map_err(library)?;
        }
        for (name, connected) in &cameras {
            let hz = grabber.clock_hz(connected.observed.dma).map_err(library)?;
            if hz != TRANSFER_CLOCK_HZ {
                return Err(CameraError::failed(format_args!(
                    "the clock for the transfers of {name} counts {hz} ticks per second, \
                     expected {TRANSFER_CLOCK_HZ}"
                ))
                .into());
            }
        }
        // Only with these settings and a high reference does the acknowledgement have the
        // levels that are read back.
        bank.clone()?;
        check_reference(grabber, channels)?;

        // Only the string order of the serial numbers decides, not the cable.
        let first = cameras
            .iter()
            .min_by_key(|(_, camera)| &camera.observed.serial);
        let (generator, triggering) =
            *first.ok_or_else(|| CameraError::failed("no camera was requested"))?;
        let source = Generator::of_channel(triggering.observed.dma)
            .ok_or_else(|| CameraError::failed("the board has no such channel"))?;
        let format = request.pixel_format;
        let all: Vec<_> = cameras.iter().map(|&(_, camera)| camera).collect();
        let applied = configuration::apply(grabber, hardware, format, &all, source);
        let applied = applied.map_err(library)?;
        let mut opened = Opened {
            board,
            board_hz: None,
            applied,
            cameras: [].into(),
            generator,
            warnings: Vec::new(),
        };
        let mut buffers = Buffers::new();
        let inspect_group = || -> Result<(), CameraError> {
            // The board rounds the width, which can make it as long as the period.
            check_pulse(opened.applied.pulse_width_us, opened.applied.frame_rate_hz)?;
            // The generators of the other cameras run idle, and nobody asks about them.
            grabber
                .count_missed_events(triggering.observed.dma)
                .map_err(library)?;
            // Read every speed before judging the rate. A slower camera later
            // in the group can change which correction would actually help.
            for (name, camera) in cameras {
                let observed = camera.observed;
                let applied = &opened.applied.cameras[&observed.serial];
                let (facts, layout) =
                    inspect(grabber, channels, observed, applied, hardware.frame_rate_hz)?;
                buffers.insert(observed.dma, (facts.driver_buffers, layout));
                opened.warnings.extend(slow_link(name, &facts));
                opened.cameras.insert(name, facts);
            }
            self.check_rate(request, &mut opened)
        };
        if let Err(error) = inspect_group() {
            return Err(opened.refused(error));
        }
        Ok((opened, triggering.observed.dma, buffers))
    }

    /// Keep the requested rate check even if the generator rounded down. If
    /// it rounded up, the cameras and board must also deliver that higher rate.
    fn check_rate(&self, request: &OpenRequest, opened: &mut Opened) -> Result<(), CameraError> {
        let rate = request
            .hardware
            .frame_rate_hz
            .max(opened.applied.frame_rate_hz);
        let connection = self.installation.connection();
        let layout = request.slot_layout(&opened.applied);
        let layout = layout.ok_or_else(|| CameraError::failed("the images are too large"))?;
        let images: Vec<_> = layout.shapes().map(|(_, shape)| shape).collect();
        opened.board_hz = connection
            .as_ref()
            .ok()
            .map(|link| link.highest_rate_hz(&images));
        for (&name, facts) in &opened.cameras {
            let camera = &opened.applied.cameras[&facts.serial];
            facts
                .limits(camera.settings.exposure_time_us)
                .check(name, rate)
                .map_err(CameraError::failed)?;
        }
        match connection {
            Ok(connection) => {
                connection
                    .check(&images, rate)
                    .map_err(CameraError::failed)?;
                opened.warnings.extend(connection.warning());
            }
            Err(error) => {
                opened
                    .warnings
                    .push(format!("{} ({error})", BoardConnection::UNKNOWN_WARNING));
            }
        }
        Ok(())
    }

    /// Fails unless an output that is set to ground is known to be low.
    ///
    /// Call this only while the board is not open in this process. The vendor's tool crashes
    /// much more often then.
    fn check_bank(&self, board_index: u64, longest: Duration) -> Result<(), CameraError> {
        let bank = self.installation.front_gpio_bank(board_index, longest)?;
        if bank != GpioBank::REQUIRED {
            return Err(CameraError::failed(format_args!(
                "front GPIO bank 0 must be configured {}; persistent gpioTool settings are {bank}",
                GpioBank::REQUIRED
            )));
        }
        Ok(())
    }

    fn after_close(&self, report: ReleaseReport, begin: Instant) -> ReleaseReport {
        let bank = self.bank_after(begin, &report.released);
        judged(report, bank)
    }

    /// The SDK can keep the board open after a failed disconnect, even if it
    /// grounded the outputs before trying to disconnect the cameras.
    fn bank_after(
        &self,
        begin: Instant,
        released: &Result<(), CameraError>,
    ) -> Result<(), CameraError> {
        if released.is_err() {
            return Err(CameraError::failed(
                "front GPIO settings unknown because the board may still be open",
            ));
        }
        let left = (SHORT_RUN_LIMIT - REPORTING).saturating_sub(begin.elapsed());
        self.check_bank(OPENED_BOARD, left)
    }
}

pub fn front_reference_high(grabber: &impl FrameGrabber, channels: &Channels) -> Fact<bool> {
    grabber
        .read(FRONT_CONNECTOR, FRONT_INPUTS)
        .map(|inputs| inputs & HIGH_REFERENCE != 0)
        .map_err(|error| channels.error(error))
}

fn check_reference(grabber: &impl FrameGrabber, channels: &Channels) -> Result<(), CameraError> {
    if !front_reference_high(grabber, channels)? {
        return Err(CameraError::failed(
            "Front GPI1 known-high reference is low, so the acknowledgement cannot work",
        ));
    }
    Ok(())
}

/// Two pulses without a pause between them would be one for the cameras.
fn check_pulse(pulse_width_us: f64, frame_rate_hz: f64) -> Result<(), CameraError> {
    let limit = TimingLimit {
        field: "hardware.pulse_width_us".to_owned(),
        actual_us: pulse_width_us,
        frame_period_us: 1e6 / frame_rate_hz,
    };
    if limit.is_met() {
        return Ok(());
    }
    Err(CameraError::failed(format_args!(
        "{} of {} must be shorter than the time between two frames, which is {:.1} us at {frame_rate_hz} Hz",
        limit.field, limit.actual_us, limit.frame_period_us
    )))
}

impl Channels {
    fn new(grabber: &impl FrameGrabber, request: &OpenRequest) -> Self {
        let name = |camera: Camera| {
            let mut requested = request.cameras.iter();
            let (&name, _) = requested.find(|(_, other)| other.hardware_id == camera.serial)?;
            Some((camera.dma, name))
        };
        Self(grabber.cameras().into_iter().filter_map(name).collect())
    }
}

/// All requested cameras in the order of their names.
fn connected<'a>(
    found: &'a [Camera],
    request: &'a OpenRequest,
) -> Result<Vec<(CameraName, Connected<'a>)>, CameraError> {
    let connect = |(&name, request): (&CameraName, &'a RequestedCamera)| {
        let camera = found
            .iter()
            .find(|camera| camera.serial == request.hardware_id);
        let camera = camera.ok_or_else(|| CameraError::CamerasMissing {
            missing: vec![request.hardware_id.clone()],
        })?;
        check_camera_model(name, &camera.model)?;
        Ok((
            name,
            Connected {
                observed: camera,
                request,
            },
        ))
    };
    request.cameras.iter().map(connect).collect()
}

/// Speeds and image layout for exactly the settings that were read back.
fn inspect(
    grabber: &impl FrameGrabber,
    channels: &Channels,
    observed: &Camera,
    applied: &CameraReadback,
    frame_rate_hz: f64,
) -> Result<(CameraFacts, ImageLayout), CameraError> {
    let channel = observed.dma;
    let limits = limits(&Ok(applied.settings.exposure_time_us), |parameter| {
        grabber
            .read(channel, parameter)
            .map_err(|error| channels.error(error))
    })?;
    let region = applied.settings.readout_region;
    let shape = ImageShape::new(region, applied.pixel_format).map_err(CameraError::failed)?;
    let link = grabber.read(channel, LINK_CONFIGURATION_STATUS);
    let layout = ImageLayout {
        width: u32::try_from(shape.width()).map_err(CameraError::failed)?,
        height: u32::try_from(shape.height()).map_err(CameraError::failed)?,
        format: configuration::of_library(shape.format()),
    };
    let facts = CameraFacts {
        serial: observed.serial.clone(),
        model: observed.model.clone(),
        connector: connector(observed.port),
        channel: channel as u8,
        driver_buffers: driver_buffers(shape, frame_rate_hz),
        sensor_readout_us: limits.readout_us,
        highest_acquisition_rate_hz: limits.sensor_hz,
        highest_transfer_rate_hz: limits.link_hz,
        // A camera without this setting works as well.
        link: link.map_err(|error| channels.error(error)),
    };
    Ok((facts, layout))
}

/// The protocol has one result for all four readings. Name the ones that
/// succeeded first so a long driver error cannot hide them.
pub fn limits(
    exposure: &Fact<f64>,
    read: impl Fn(Parameter<f64, ReadOnly>) -> Fact<f64>,
) -> Fact<CameraLimits> {
    let sensor = read(RESULTING_ACQUISITION_FRAME_RATE);
    let link = read(RESULTING_TRANSFER_FRAME_RATE);
    let readout = read(SENSOR_READOUT_TIME);
    if let (Ok(&exposure_us), Ok(&sensor_hz), Ok(&link_hz), Ok(&readout_us)) = (
        exposure.as_ref(),
        sensor.as_ref(),
        link.as_ref(),
        readout.as_ref(),
    ) {
        return Ok(CameraLimits {
            sensor_hz,
            link_hz,
            exposure_us,
            readout_us,
        });
    }
    let mut known = Vec::new();
    let mut failures = Vec::new();
    for (name, value, unit) in [
        ("exposure", exposure, "us"),
        ("acquisition", &sensor, "Hz"),
        ("transfer", &link, "Hz"),
        ("readout", &readout, "us"),
    ] {
        match value {
            Ok(number) => known.push(format!("{name} {number} {unit}")),
            Err(error) => failures.push(error.to_string()),
        }
    }
    known.extend(failures);
    Err(CameraError::failed(known.join(", ")))
}

/// The number that is printed at the connector.
pub fn connector(port: u32) -> u8 {
    port as u8 + 1
}

/// The camera works also with a slower link, but it can carry fewer images.
fn slow_link(name: CameraName, facts: &CameraFacts) -> Option<String> {
    let link = facts.link.as_ref().ok()?;
    (!link.starts_with("CXP12_")).then(|| {
        format!("{name} is connected with {link}, which is not CXP-12, check its cable and plugs")
    })
}

/// Puts the outputs to ground and gives the board back. Tries every step. Only [`judged`] says
/// whether ground is low.
fn give_back(grabber: impl FrameGrabber, channels: &Channels) -> ReleaseReport {
    let triggers_stopped = stop_generators(&grabber, None).and(ground_trigger_output(&grabber));
    let acknowledgement_low = grabber.write(FRONT_CONNECTOR, FRONT_OUTPUT_1, FrontOutput::Ground);
    let released = grabber.close();
    let done = |result: Result<(), Error>| result.map_err(|error| channels.error(error));
    ReleaseReport {
        triggers_stopped: done(triggers_stopped),
        acknowledgement_low: done(acknowledgement_low),
        released: done(released),
    }
}

/// The report about outputs at ground. With another `bank` than the required one, or an unknown
/// one, that proves no level.
fn judged(report: ReleaseReport, bank: Result<(), CameraError>) -> ReleaseReport {
    ReleaseReport {
        triggers_stopped: report.triggers_stopped.and(bank.clone()),
        acknowledgement_low: report.acknowledgement_low.and(bank),
        released: report.released,
    }
}

/// Stops the generators of all cameras, also after an error, and returns the first
/// one. A camera can listen to the generator of any other.
pub fn stop_generators(grabber: &impl FrameGrabber, active: Option<u32>) -> Result<(), Error> {
    // A call on an idle channel can hang. Stop the source of the pulses first.
    let stop = |channel| grabber.write(channel, TRIGGER_STATE, TriggerState::SyncStop);
    let first = active.map_or(Ok(()), stop);
    grabber
        .cameras()
        .into_iter()
        .map(|camera| camera.dma)
        .filter(|&channel| Some(channel) != active)
        .map(stop)
        .fold(first, Result::and)
}

/// The library does this as well when it gives the board back, but its error does not say
/// whether an output or something else failed.
pub fn ground_trigger_output(grabber: &impl FrameGrabber) -> Result<(), Error> {
    grabber.write(FRONT_CONNECTOR, FRONT_OUTPUT_0, FrontOutput::Ground)
}

/// The library has given back what it could. Asks for the `bank` only if the outputs are at
/// ground.
fn not_opened(
    NotOpened { error, outputs }: NotOpened,
    bank: impl FnOnce(&Result<(), CameraError>, &CameraError) -> Result<(), CameraError>,
) -> OpenFailure {
    let none = Channels::default();
    let (cause, released) = match error {
        Error::Cleanup {
            cause: Some(cause),
            failures,
        } if outputs != OutputState::Untouched => {
            let cause = none.error(*cause);
            let failures = Error::Cleanup {
                cause: None,
                failures,
            };
            (cause, Err(none.error(failures)))
        }
        error => (none.error(error), Ok(())),
    };
    let safe = match outputs {
        OutputState::Untouched => None,
        // The board was open for this, which has stopped its generators.
        OutputState::Grounded => Some(bank(&released, &cause)),
        OutputState::Unknown => Some(Err(cause.clone())),
    };
    OpenFailure {
        readback: None,
        released: safe.map(|safe| {
            Box::new(ReleaseReport {
                triggers_stopped: safe.clone(),
                acknowledgement_low: safe,
                released,
            })
        }),
        error: cause,
    }
}
