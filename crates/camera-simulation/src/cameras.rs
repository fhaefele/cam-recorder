use std::{
    collections::{BTreeMap, VecDeque},
    io::Write,
    sync::{Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, Instant},
};

use cam_recorder_camera_process::{CameraDriver, Cameras, CapturedImage, ImageFacts, OpenFailure};
use cam_recorder_camera_protocol::{
    CameraCounters, CameraError, CameraFacts, CounterReading, MonotonicNanos, OpenRequest, Opened,
    ReleaseReport,
};
use cam_recorder_config::{CameraReadback, Readback};
use cam_recorder_images::ImageShape;
use cam_recorder_model::{CameraName, ReadoutRegion};

use crate::{
    DifferentSetting, Fault, Incident, Pace, Script, Setting, Step,
    board::{ACKNOWLEDGEMENT_HIGH, ACKNOWLEDGEMENT_LOW, Connection, PULSES_OFF, PULSES_ON, begun},
    picture,
};

/// Driver buffers of each camera.
pub const BUFFERS: usize = 10;
/// Largest accepted difference between a requested setting and its readback.
pub const TOLERANCE: f64 = 0.001;
/// The pulse counter before the first pulse. It has 16 bits, so it wraps soon.
pub const FIRST_PULSE_COUNT: u64 = 65_500;

const POLL_INTERVAL: Duration = Duration::from_micros(250);

/// Sensor readout time of an image with this many rows.
pub fn readout_us(height: u64) -> f64 {
    height as f64 * 4680.0 / 2048.0
}

#[derive(Debug)]
pub struct SimulatedDriver {
    script: Script,
}

impl SimulatedDriver {
    pub fn new(script: Script) -> Self {
        Self { script }
    }
}

impl CameraDriver for SimulatedDriver {
    type Cameras = SimulatedCameras;

    fn open(self, request: &OpenRequest) -> Result<(SimulatedCameras, Opened), OpenFailure> {
        let untouched = |error| OpenFailure {
            error,
            released: None,
        };
        let hardware = Hardware::connect(self.script).map_err(untouched)?;
        hardware.enter(Step::Open).map_err(untouched)?;
        let absent = |id: &String| hardware.script.absent.contains(id);
        let ids = request.cameras.values().map(|camera| &camera.hardware_id);
        let missing: Vec<_> = ids.filter(|id| absent(id)).cloned().collect();
        if !missing.is_empty() {
            return Err(untouched(CameraError::CamerasMissing { missing }));
        }

        match set_up(&hardware.script, request) {
            Ok((opened, cameras)) => {
                hardware.make_safe();
                let cameras = SimulatedCameras::new(hardware, &opened, cameras);
                Ok((cameras, opened))
            }
            Err(error) => Err(OpenFailure {
                error,
                released: Some(Box::new(hardware.make_safe())),
            }),
        }
    }

    fn clean_up(self) -> ReleaseReport {
        let connected = Hardware::connect(self.script).and_then(|hardware| {
            hardware.enter(Step::CleanUp)?;
            Ok(hardware)
        });
        match connected {
            Ok(hardware) => hardware.make_safe(),
            Err(error) => ReleaseReport {
                triggers_stopped: Err(error.clone()),
                acknowledgement_low: Err(error.clone()),
                released: Err(error),
            },
        }
    }
}

/// The board and the script, which decides about every call.
#[derive(Debug)]
struct Hardware {
    script: Script,
    board: Connection,
}

impl Hardware {
    fn connect(script: Script) -> Result<Self, CameraError> {
        let board = Connection::new(script.board.as_deref()).map_err(CameraError::failed)?;
        board.claim().map_err(CameraError::failed)?;
        Ok(Self { script, board })
    }

    /// Lets the script act before a call has its effect.
    fn enter(&self, step: Step) -> Result<(), CameraError> {
        let frequent = matches!(
            step,
            Step::TakeImage { .. } | Step::ReadFrontInput | Step::ReadCounters
        );
        let faults = self.script.faults.iter().filter(|(at, _)| *at == step);
        // Thousands of lines would hide the others.
        if !frequent || faults.clone().next().is_some() {
            self.board.note(&begun(step));
        }
        for (_, fault) in faults {
            match fault {
                Fault::Hang => loop {
                    thread::park();
                },
                Fault::Crash => crash(),
                Fault::Fail(text) => return Err(CameraError::failed(text)),
                Fault::Slow(time) => thread::sleep(*time),
                Fault::Print(bytes) => print(*bytes),
            }
        }
        Ok(())
    }

    fn make_safe(&self) -> ReleaseReport {
        // Opening a board that the previous process left behind stops its pulses.
        self.board.note(PULSES_OFF);
        self.board.note(ACKNOWLEDGEMENT_LOW);
        ReleaseReport {
            triggers_stopped: Ok(()),
            acknowledgement_low: Ok(()),
            released: Ok(()),
        }
    }
}

fn crash() -> ! {
    use rustix::process::{DumpableBehavior, set_dumpable_behavior};
    // The system would otherwise spend seconds on a crash report.
    let _ = set_dumpable_behavior(DumpableBehavior::NotDumpable);
    std::process::abort()
}

fn print(bytes: u64) {
    let line = [b'v'; 99];
    let text = [&line[..], b"\n"].concat();
    for _ in 0..bytes.div_ceil(100) {
        // A library that logs does not care either whether anybody reads it.
        let _ = std::io::stdout().write_all(&text);
        let _ = std::io::stderr().write_all(&text);
    }
}

#[derive(Debug)]
pub struct SimulatedCameras {
    hardware: Hardware,
    period_ns: f64,
    generator: CameraName,
    cameras: BTreeMap<CameraName, Camera>,
    state: Mutex<State>,
}

#[derive(Debug)]
struct Camera {
    shape: ImageShape,
    /// From the pulse to the end of the transfer.
    transfer_ns: u64,
}

#[derive(Debug, Default)]
struct State {
    acquiring: bool,
    capture_began: Option<Instant>,
    generator: Generator,
    streams: BTreeMap<CameraName, Stream>,
}

#[derive(Debug, Default)]
struct Generator {
    running: bool,
    /// The last pulse before the latest start, and the time of that start.
    base: u64,
    started_ns: u64,
    /// The last pulse.
    sent: u64,
}

/// The driver's side of one camera.
#[derive(Debug, Default)]
struct Stream {
    /// The last pulse whose image was decided about.
    pulse: u64,
    /// The number of the last image, delivered or lost.
    number: u64,
    /// The number of the last image that was taken.
    taken: u64,
    lost: u64,
    waiting: VecDeque<Arrived>,
    held: usize,
    free_buffers: Vec<Vec<u8>>,
}

#[derive(Clone, Copy, Debug)]
struct Arrived {
    pulse: u64,
    number: u64,
    transferred_ns: u64,
}

/// Applies the requested settings with the differences that the script asks for.
fn set_up(
    script: &Script,
    request: &OpenRequest,
) -> Result<(Opened, BTreeMap<CameraName, Camera>), CameraError> {
    let mut applied = BTreeMap::new();
    let mut facts = BTreeMap::new();
    let mut cameras = BTreeMap::new();
    for (connector, (&name, camera)) in (1..).zip(&request.cameras) {
        let mut settings = camera.settings.clone();
        for different in &script.different_settings {
            if different.camera == name {
                different.apply(&mut settings)?;
            }
        }
        let shape = ImageShape::new(settings.readout_region, request.pixel_format)
            .map_err(CameraError::failed)?;
        let sensor_readout_us = readout_us(settings.readout_region.height());
        let transfer_us = settings.exposure_time_us + sensor_readout_us;
        let simulated = Camera {
            shape,
            transfer_ns: (transfer_us * 1e3) as u64,
        };
        cameras.insert(name, simulated);
        let camera_facts = CameraFacts {
            model: "simulated".to_owned(),
            connector,
            sensor_readout_us,
            highest_frame_rate_hz: 1e6 / sensor_readout_us,
        };
        facts.insert(name, camera_facts);
        let readback = CameraReadback {
            pixel_format: request.pixel_format,
            settings,
        };
        applied.insert(camera.hardware_id.clone(), readback);
    }
    let generator = cameras.keys().next().copied();
    let opened = Opened {
        applied: Readback {
            frame_rate_hz: request.hardware.frame_rate_hz,
            pulse_width_us: request.hardware.pulse_width_us,
            cameras: applied,
        },
        cameras: facts,
        generator: generator.ok_or_else(|| CameraError::failed("no camera was requested"))?,
    };
    Ok((opened, cameras))
}

impl SimulatedCameras {
    fn new(hardware: Hardware, opened: &Opened, cameras: BTreeMap<CameraName, Camera>) -> Self {
        // Drawing a whole image takes too long during a capture.
        let streams = cameras.iter().map(|(&name, camera)| {
            let stream = Stream {
                free_buffers: vec![picture::new_buffer(name, camera.shape); BUFFERS],
                ..Stream::default()
            };
            (name, stream)
        });
        Self {
            period_ns: 1e9 / opened.applied.frame_rate_hz,
            generator: opened.generator,
            state: Mutex::new(State {
                streams: streams.collect(),
                ..State::default()
            }),
            cameras,
            hardware,
        }
    }

    /// Everything that happened until now has its effect in the result.
    fn state(&self) -> MutexGuard<'_, State> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let now = MonotonicNanos::now().0;
        let generator = &mut state.generator;
        if generator.running && self.hardware.script.pace == Pace::RealTime {
            let passed = now.saturating_sub(generator.started_ns) as f64;
            generator.sent = generator.base + (passed / self.period_ns) as u64;
        }
        if state.acquiring {
            for (&name, camera) in &self.cameras {
                self.receive(name, camera, &mut state, now);
            }
        }
        state
    }

    /// Moves the images that have arrived into the buffers of the driver.
    fn receive(&self, name: CameraName, camera: &Camera, state: &mut State, now: u64) {
        let State {
            generator, streams, ..
        } = state;
        let Some(stream) = streams.get_mut(&name) else {
            return;
        };
        while stream.pulse < generator.sent {
            let pulse = stream.pulse + 1;
            let (mut skipped, mut lost, mut late) = (false, false, Duration::ZERO);
            for incident in &self.hardware.script.incidents {
                match *incident {
                    Incident::SkippedPulse { camera, pulse: at } => {
                        skipped |= (camera, at) == (name, pulse);
                    }
                    Incident::Silent { camera, from_pulse } => {
                        skipped |= camera == name && from_pulse <= pulse;
                    }
                    Incident::LostImage { camera, pulse: at } => {
                        lost |= (camera, at) == (name, pulse);
                    }
                    Incident::LateImage {
                        camera,
                        pulse: at,
                        by,
                    } if (camera, at) == (name, pulse) => late = by,
                    Incident::LateImage { .. } => {}
                }
            }
            let after_start = (pulse - generator.base) as f64 * self.period_ns;
            let transferred_ns = generator.started_ns
                + after_start as u64
                + camera.transfer_ns
                + late.as_nanos() as u64;
            let on_its_way = self.hardware.script.pace == Pace::RealTime && transferred_ns > now;
            if !skipped && on_its_way {
                return;
            }
            stream.pulse = pulse;
            if skipped {
                continue;
            }
            stream.number += 1;
            if lost || stream.waiting.len() + stream.held >= BUFFERS {
                stream.lost += 1;
                continue;
            }
            stream.waiting.push_back(Arrived {
                pulse,
                number: stream.number,
                transferred_ns,
            });
        }
    }

    /// With [`Pace::WhenTaken`] a wait causes the next pulse, unless a camera that
    /// stopped delivering would then make the others lose images. Returns whether
    /// it did.
    fn request_pulse(&self, state: &mut State) -> bool {
        let room = |stream: &Stream| stream.waiting.len() + stream.held < BUFFERS / 2;
        let possible = self.hardware.script.pace == Pace::WhenTaken
            && state.generator.running
            && state.streams.values().all(room);
        state.generator.sent += u64::from(possible);
        possible
    }
}

impl DifferentSetting {
    fn apply(&self, settings: &mut cam_recorder_config::CameraSettings) -> Result<(), CameraError> {
        let region = settings.readout_region;
        let [x, y, width, height] = region.to_array();
        let (name, requested) = match self.setting {
            Setting::ExposureTime => ("ExposureTime", settings.exposure_time_us),
            Setting::Gain => ("Gain", settings.gain_db),
            Setting::BlackLevel => ("BlackLevel", settings.black_level),
            Setting::Gamma => ("Gamma", settings.gamma),
            Setting::Width => ("Width", width as f64),
            Setting::Height => ("Height", height as f64),
        };
        if (requested - self.value).abs() > TOLERANCE {
            return Err(CameraError::SettingDiffers {
                camera: Some(self.camera),
                setting: name.to_owned(),
                requested: requested.to_string(),
                actual: self.value.to_string(),
            });
        }
        let resized =
            |width, height| ReadoutRegion::new(x, y, width, height).map_err(CameraError::failed);
        match self.setting {
            Setting::ExposureTime => settings.exposure_time_us = self.value,
            Setting::Gain => settings.gain_db = self.value,
            Setting::BlackLevel => settings.black_level = self.value,
            Setting::Gamma => settings.gamma = self.value,
            Setting::Width => settings.readout_region = resized(self.value as u64, height)?,
            Setting::Height => settings.readout_region = resized(width, self.value as u64)?,
        }
        Ok(())
    }
}

impl Cameras for SimulatedCameras {
    type Image<'a> = SimulatedImage<'a>;

    fn start_acquisition(&self) -> Result<(), CameraError> {
        self.hardware.enter(Step::StartAcquisition)?;
        let mut state = self.state();
        if state.acquiring || state.generator.running {
            return Err(CameraError::failed(
                "acquisition starts while it runs or while pulses come",
            ));
        }
        state.acquiring = true;
        state.capture_began = Some(Instant::now());
        let sent = state.generator.sent;
        for stream in state.streams.values_mut() {
            *stream = Stream {
                pulse: sent,
                free_buffers: std::mem::take(&mut stream.free_buffers),
                ..Stream::default()
            };
        }
        Ok(())
    }

    fn stop_acquisition(&self) -> Result<(), CameraError> {
        self.hardware.enter(Step::StopAcquisition)?;
        let mut state = self.state();
        if state.streams.values().any(|stream| stream.held > 0) {
            return Err(CameraError::failed("images are held"));
        }
        state.acquiring = false;
        Ok(())
    }

    fn start_triggers(&self) -> Result<(), CameraError> {
        self.hardware.enter(Step::StartTriggers)?;
        let mut state = self.state();
        if !state.acquiring {
            return Err(CameraError::failed("pulses start without acquisition"));
        }
        state.generator = Generator {
            running: true,
            base: state.generator.sent,
            started_ns: MonotonicNanos::now().0,
            sent: state.generator.sent,
        };
        self.hardware.board.note(PULSES_ON);
        Ok(())
    }

    fn stop_triggers(&self) -> Result<(), CameraError> {
        self.hardware.enter(Step::StopTriggers)?;
        self.state().generator.running = false;
        self.hardware.board.note(PULSES_OFF);
        Ok(())
    }

    fn wait_image(
        &self,
        camera: CameraName,
        deadline: Instant,
    ) -> Result<Option<SimulatedImage<'_>>, CameraError> {
        let shape = match self.cameras.get(&camera) {
            Some(camera) => camera.shape,
            None => return Err(CameraError::failed("there is no such camera")),
        };
        loop {
            let mut state = self.state();
            if !state.acquiring {
                return Err(CameraError::failed("acquisition is stopped"));
            }
            let mut arrived = None;
            let mut requested = false;
            if let Some(stream) = state.streams.get_mut(&camera)
                && let Some(image) = stream.waiting.pop_front()
            {
                stream.held += 1;
                let missing_before = image.number - stream.taken - 1;
                stream.taken = image.number;
                let facts = ImageFacts {
                    number: image.number,
                    transferred_ns: image.transferred_ns,
                    missing_before,
                    lost: stream.lost,
                };
                arrived = Some((image.pulse, facts, stream.free_buffers.pop()));
            } else {
                requested = self.request_pulse(&mut state);
            }
            drop(state);
            if let Some((pulse, facts, buffer)) = arrived {
                let mut pixels = buffer.unwrap_or_else(|| picture::new_buffer(camera, shape));
                picture::deliver(&mut pixels, camera, pulse, shape);
                // Dropping it gives the buffer back if the script lets this fail.
                let image = SimulatedImage {
                    cameras: self,
                    camera,
                    facts,
                    pixels,
                };
                self.hardware.enter(Step::TakeImage { camera, pulse })?;
                return Ok(Some(image));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            if !requested {
                thread::sleep(POLL_INTERVAL.min(deadline - now));
            }
        }
    }

    fn waiting_images(&self, camera: CameraName) -> Result<u64, CameraError> {
        let state = self.state();
        let stream = state.streams.get(&camera);
        Ok(stream.map_or(0, |stream| stream.waiting.len() as u64))
    }

    fn lost_images(&self, camera: CameraName) -> Result<u64, CameraError> {
        let state = self.state();
        Ok(state.streams.get(&camera).map_or(0, |stream| stream.lost))
    }

    fn pulse_count(&self) -> Result<u64, CameraError> {
        Ok((FIRST_PULSE_COUNT + self.state().generator.sent) % (1 << 16))
    }

    fn counters(&self, camera: CameraName) -> CameraCounters {
        if self.hardware.enter(Step::ReadCounters).is_err() {
            return CameraCounters::default();
        }
        let none = CounterReading::Value(0);
        let count = |count| CounterReading::Value(count);
        let is_generator = camera == self.generator;
        CameraCounters {
            packet_buffer_overflows: none,
            frames_lost: none,
            frames_corrupt: none,
            trigger_acks_missing: none,
            period_limit_exceeded: none,
            pulses_in: none,
            pulses_out: self
                .pulse_count()
                .map_or(CounterReading::Unavailable, count),
            missed_triggers: none,
            // A real board normally shows this for the generator.
            missing_response: count(is_generator.into()),
        }
    }

    fn front_input(&self) -> Result<bool, CameraError> {
        self.hardware.enter(Step::ReadFrontInput)?;
        let began = self.state().capture_began;
        let passed = began.map_or(Duration::ZERO, |began| began.elapsed());
        let levels = self.hardware.script.front_input.iter();
        let current = levels.take_while(|(from, _)| *from <= passed).last();
        Ok(current.is_some_and(|&(_, high)| high))
    }

    fn set_acknowledgement(&self, high: bool) -> Result<(), CameraError> {
        let (step, line) = if high {
            (Step::RaiseAcknowledgement, ACKNOWLEDGEMENT_HIGH)
        } else {
            (Step::LowerAcknowledgement, ACKNOWLEDGEMENT_LOW)
        };
        self.hardware.enter(step)?;
        self.hardware.board.note(line);
        Ok(())
    }

    fn close(self) -> Result<(), CameraError> {
        self.hardware.enter(Step::Close)?;
        self.hardware.board.note("closed");
        Ok(())
    }
}

#[derive(Debug)]
pub struct SimulatedImage<'a> {
    cameras: &'a SimulatedCameras,
    camera: CameraName,
    facts: ImageFacts,
    pixels: Vec<u8>,
}

impl CapturedImage for SimulatedImage<'_> {
    fn facts(&self) -> ImageFacts {
        self.facts
    }

    fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    fn release(self) -> Result<(), CameraError> {
        Ok(())
    }
}

impl Drop for SimulatedImage<'_> {
    fn drop(&mut self) {
        if let Some(stream) = self.cameras.state().streams.get_mut(&self.camera) {
            stream.held -= 1;
            stream.free_buffers.push(std::mem::take(&mut self.pixels));
        }
    }
}
