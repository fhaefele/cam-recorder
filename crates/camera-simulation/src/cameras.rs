use std::{
    collections::{BTreeMap, VecDeque},
    io::Write,
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU32, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant},
};

use cam_recorder_camera_process::{
    CameraDriver, Cameras, CapturedImage, DeliveryTiming, ImageFacts, LinkErrorCounts, OpenFailure,
};
use cam_recorder_camera_protocol::{
    CameraCounters, CameraError, CameraFacts, CounterReading, Discovery, FailedImage, Frame,
    ImageStatus, Inventory, MonotonicNanos, OpenRefusal, OpenRequest, Opened, ReleaseReport,
    driver_buffers,
};
use cam_recorder_config::{CameraReadback, Readback};
use cam_recorder_images::ImageShape;
use cam_recorder_model::{CameraName, ReadoutRegion};

use crate::{
    DifferentSetting, Fault, Incident, Moment, Pace, Script, Setting, Step,
    board::{
        ACKNOWLEDGEMENT_HIGH, ACKNOWLEDGEMENT_LOW, CLOSED, Connection, PASSES_PULSES_ON,
        PULSES_OFF, PULSES_ON, TRIGGER_OUTPUT_LOW, begun,
    },
    inventory, picture,
    timings::Timings,
};

/// With [`Pace::WhenTaken`], images of a camera that may wait before the next pulse.
const AHEAD: usize = 5;
/// The code of the driver for an image that the transfer damaged.
pub const TRANSFER_ERROR: i32 = -7001;
/// Largest accepted difference between a requested setting and its readback.
pub const TOLERANCE: f64 = 0.001;
/// The pulse counter before the first pulse. It has 16 bits, so it wraps soon.
pub const FIRST_PULSE_COUNT: u64 = 65_500;

/// How far a transfer time is from its middle at most, as measured at 100 Hz.
pub const JITTER_NS: u64 = 70_000;
/// See [`Incident::LostAfterStop`].
const LOST_AFTER_STOP: Duration = Duration::from_millis(5);

const POLL_INTERVAL: Duration = Duration::from_micros(250);

/// Use only past local observations. Real transfer timestamps may be on
/// a different clock. Bound the extra polling even when an image is missing.
fn cadence_sleep(elapsed: Duration, period: Duration) -> Duration {
    let early = Duration::from_micros(350);
    let late = Duration::from_micros(200);
    let short = Duration::from_micros(10);
    if elapsed > period.saturating_add(late) {
        return POLL_INTERVAL;
    }
    period
        .saturating_sub(elapsed)
        .saturating_sub(early)
        .clamp(short, POLL_INTERVAL)
}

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

    fn search(self, step: Step) -> Discovery {
        let hardware = match Hardware::connect(self.script) {
            Ok(hardware) => hardware,
            Err(error) => {
                return Discovery {
                    found: Err(error),
                    released: None,
                };
            }
        };
        let (safe, found) = hardware.search(step);
        Discovery {
            found,
            released: Some(safe),
        }
    }
}

pub struct SimulatedSurvey {
    hardware: Hardware,
    safe: ReleaseReport,
}

fn untouched(error: CameraError) -> OpenFailure {
    OpenFailure {
        error,
        readback: None,
        released: None,
    }
}

impl CameraDriver for SimulatedDriver {
    type Cameras = SimulatedCameras;
    type Survey = SimulatedSurvey;

    const LONGEST_OPENING: Duration = Duration::from_secs(10);

    fn open(self, request: &OpenRequest) -> Result<(SimulatedCameras, Opened), OpenFailure> {
        let hardware = Hardware::connect(self.script).map_err(untouched)?;
        hardware.open(request, None)
    }

    fn survey(self) -> Result<(Self::Survey, Inventory), OpenFailure> {
        let hardware = Hardware::connect(self.script).map_err(untouched)?;
        let (safe, found) = hardware.search(Step::Discover);
        let board = SimulatedSurvey { hardware, safe };
        match found.and_then(|inventory| {
            board.safe.triggers_stopped.clone()?;
            board.safe.acknowledgement_low.clone()?;
            Ok(inventory)
        }) {
            Ok(inventory) => Ok((board, inventory)),
            Err(error) => Err(OpenFailure {
                error,
                readback: None,
                released: Some(Box::new(Self::close_survey(board))),
            }),
        }
    }

    fn close_survey(board: Self::Survey) -> ReleaseReport {
        ReleaseReport {
            released: board.hardware.close(),
            ..board.safe
        }
    }

    fn configure(
        board: Self::Survey,
        request: &OpenRequest,
    ) -> Result<(Self::Cameras, Opened), OpenFailure> {
        board.hardware.open(request, Some(board.safe))
    }

    fn discover(self) -> Discovery {
        self.search(Step::Discover)
    }

    fn identities(self) -> Discovery {
        self.search(Step::Identify)
    }

    fn clean_up(self) -> ReleaseReport {
        let connected = Hardware::connect(self.script).and_then(|hardware| {
            hardware.call(Step::CleanUp, || Ok(()))?;
            Ok(hardware)
        });
        match connected {
            Ok(hardware) => hardware.make_safe(),
            Err(error) => unknown(&error),
        }
    }
}

/// The report if every step failed.
fn unknown(error: &CameraError) -> ReleaseReport {
    ReleaseReport {
        triggers_stopped: Err(error.clone()),
        acknowledgement_low: Err(error.clone()),
        released: Err(error.clone()),
    }
}

/// The board and the script, which decides about every call.
#[derive(Debug)]
struct Hardware {
    script: Script,
    board: Connection,
    picture_offset: u64,
    /// How many calls there were at the moment of each fault of the script.
    happened: Vec<AtomicU32>,
    /// Held for ever by a call that hangs with it.
    library: Mutex<()>,
}

impl Hardware {
    fn connect(script: Script) -> Result<Self, CameraError> {
        let board = Connection::new(script.board.as_deref()).map_err(CameraError::failed)?;
        if !script.board_is_shared {
            board.claim().map_err(CameraError::failed)?;
        }
        Ok(Self {
            picture_offset: 0,
            happened: script.faults.iter().map(|_| AtomicU32::new(0)).collect(),
            script,
            board,
            library: Mutex::default(),
        })
    }

    fn search(&self, step: Step) -> (ReleaseReport, Result<Inventory, CameraError>) {
        // As on a real board, before the search can fail.
        let safe = self.make_safe();
        let found = self.call(step, || {
            let planned = self.script.inventory.clone();
            Ok(planned.unwrap_or_else(inventory))
        });
        (safe, found)
    }

    /// The search always uses the initial script, even when a later opening
    /// shares its connection.
    fn select_script(&mut self) -> Result<(), CameraError> {
        if !self.script.later_opens.is_empty() {
            let path = self.script.board.as_deref().ok_or_else(|| {
                CameraError::failed("a sequence of opens needs a simulated board")
            })?;
            let previous = crate::Board::read(path.as_ref())
                .map_err(CameraError::failed)?
                .calls(Step::Open);
            if previous > 0 {
                let next =
                    self.script.later_opens.get(previous - 1).ok_or_else(|| {
                        CameraError::failed("no script for this extra camera open")
                    })?;
                self.script = Script::from_argument(next).map_err(CameraError::failed)?;
                self.happened = self
                    .script
                    .faults
                    .iter()
                    .map(|_| AtomicU32::new(0))
                    .collect();
                self.picture_offset = (previous as u64) << 24;
            }
        }
        Ok(())
    }

    fn open(
        mut self,
        request: &OpenRequest,
        surveyed: Option<ReleaseReport>,
    ) -> Result<(SimulatedCameras, Opened), OpenFailure> {
        let mut is_open = false;
        let opened = self.select_script().and_then(|()| {
            self.call(Step::Open, || {
                is_open = true;
                Ok(())
            })
        });
        let was_surveyed = surveyed.is_some();
        let release = |mut report: ReleaseReport| {
            if was_surveyed {
                report.released = self.close();
            }
            Box::new(report)
        };
        if let Err(error) = opened {
            // A fault after the effect leaves the outputs unknown. Before
            // the effect we still own any board used for the survey.
            let released = if is_open {
                Some(unknown(&error))
            } else {
                surveyed
            };
            return Err(OpenFailure {
                error,
                readback: None,
                released: released.map(release),
            });
        }
        let safe = surveyed.unwrap_or_else(|| self.make_safe());
        let absent = |id: &String| self.script.absent.contains(id);
        let ids = request.cameras.values().map(|camera| &camera.hardware_id);
        let missing: Vec<_> = ids.filter(|id| absent(id)).cloned().collect();
        if !missing.is_empty() {
            return Err(OpenFailure {
                error: CameraError::CamerasMissing { missing },
                readback: None,
                released: Some(release(safe)),
            });
        }

        match set_up(&self.script, request) {
            Ok((opened, cameras)) => {
                if request.hardware.frame_trigger_output_enabled {
                    self.board.note(PASSES_PULSES_ON);
                }
                let cameras = SimulatedCameras::new(self, &opened, cameras);
                Ok((cameras, opened))
            }
            Err(OpenRefusal { error, readback }) => Err(OpenFailure {
                error,
                readback,
                released: Some(release(safe)),
            }),
        }
    }

    fn close(&self) -> Result<(), CameraError> {
        self.call(Step::Close, || {
            self.board.note(CLOSED);
            Ok(())
        })
    }

    /// Makes one call, in which the script decides what goes wrong.
    fn call<T>(
        &self,
        step: Step,
        effect: impl FnOnce() -> Result<T, CameraError>,
    ) -> Result<T, CameraError> {
        // Whoever sees that a call has begun can rely on the lock of one that hangs
        // with it.
        let library = self.library();
        let frequent = matches!(
            step,
            Step::WaitImage { .. }
                | Step::TakeImage { .. }
                | Step::ReleaseImage { .. }
                | Step::ReadFrontInput
                | Step::ReadCounters
                | Step::ReadLostImages { .. }
                | Step::ReadWaitingImages { .. }
                | Step::ReadLinkErrors { .. }
                | Step::ReadPulseCount
        );
        // Thousands of lines would hide the others.
        if !frequent || self.script.faults.iter().any(|fault| fault.step == step) {
            self.board.note(&begun(step));
        }
        self.fault(step, Moment::BeforeEffect, library)?;
        let result = effect()?;
        self.fault(step, Moment::AfterEffect, self.library())?;
        Ok(result)
    }

    fn library(&self) -> MutexGuard<'_, ()> {
        self.library.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn fault(
        &self,
        step: Step,
        moment: Moment,
        library: MutexGuard<'_, ()>,
    ) -> Result<(), CameraError> {
        let mut library = Some(library);
        for (planned, happened) in self.script.faults.iter().zip(&self.happened) {
            if (planned.step, planned.moment) != (step, moment) {
                continue;
            }
            let calls = happened.fetch_add(1, Relaxed);
            let is_over = |times| calls - planned.after >= times;
            if calls < planned.after || planned.times.is_some_and(is_over) {
                continue;
            }
            if planned.fault != Fault::HangWithLock {
                library = None;
            }
            match &planned.fault {
                Fault::Hang | Fault::HangWithLock => hang(),
                Fault::Panic => panic!("the script asked for this"),
                Fault::Crash => crash(),
                Fault::Fail(text) => return Err(CameraError::failed(text)),
                Fault::Slow(time) => thread::sleep(*time),
                Fault::Print(bytes) => print(*bytes),
            }
        }
        drop(library);
        Ok(())
    }

    fn make_safe(&self) -> ReleaseReport {
        // Opening a board that the previous process left behind stops its pulses.
        let safe = self.call(Step::MakeSafe, || {
            self.board.note(PULSES_OFF);
            self.board.note(ACKNOWLEDGEMENT_LOW);
            self.board.note(TRIGGER_OUTPUT_LOW);
            Ok(())
        });
        ReleaseReport {
            triggers_stopped: safe.clone(),
            acknowledgement_low: safe,
            released: Ok(()),
        }
    }
}

fn hang() -> ! {
    loop {
        thread::park();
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
    timings: Option<Mutex<Timings>>,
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
    stopped_at: Option<Instant>,
    capture_began: Option<Instant>,
    generator: Generator,
    streams: BTreeMap<CameraName, Stream>,
}

impl State {
    fn pulses_running(&self) -> bool {
        self.generator.running
            || (self.acquiring
                && self.generator.foreign
                && MonotonicNanos::now().0 >= self.generator.started_ns)
    }
}

#[derive(Debug, Default)]
struct Generator {
    /// What the recorder asked the board to do, independent of foreign pulses.
    running: bool,
    /// An external source owns the clock, possibly with a start still pending.
    foreign: bool,
    /// The last pulse before the latest start, and the time of that start.
    base: u64,
    started_ns: u64,
    /// The last pulse.
    sent: u64,
}

impl Generator {
    fn start_clock(&mut self, delay: Duration) {
        self.base = self.sent;
        let delay = u64::try_from(delay.as_nanos()).unwrap_or(u64::MAX);
        self.started_ns = MonotonicNanos::now().0.saturating_add(delay);
    }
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
    /// Counters of the board, which no start sets back.
    lost_on_board: u64,
    trigger_acks_missing: u64,
    /// Counted by the camera since the process began.
    link_errors: u64,
    /// When an image arrives that no pulse asked for.
    stray_at: Option<u64>,
    waiting: VecDeque<Arrived>,
    empty_polls: u64,
    last_receipt: Option<Instant>,
    held: usize,
    /// Those that no held image occupies, so an image waits in some of them.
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
) -> Result<(Opened, BTreeMap<CameraName, Camera>), OpenRefusal> {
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
            serial: camera.hardware_id.clone(),
            model: "simulated".to_owned(),
            connector,
            channel: connector - 1,
            sensor_readout_us,
            driver_buffers: driver_buffers(shape, request.hardware.frame_rate_hz),
            highest_acquisition_rate_hz: 1e6 / sensor_readout_us,
            highest_transfer_rate_hz: 1.25e6 / sensor_readout_us,
            link: Ok("simulated".to_owned()),
        };
        facts.insert(name, camera_facts);
        let readback = CameraReadback {
            pixel_format: request.pixel_format,
            settings,
        };
        applied.insert(camera.hardware_id.clone(), readback);
    }
    let generator = facts
        .iter()
        .min_by_key(|(_, facts)| &facts.serial)
        .map(|(&name, _)| name);
    let search = script.inventory.clone().unwrap_or_else(inventory);
    let shapes: Vec<_> = cameras.values().map(|camera| camera.shape).collect();
    let mut opened = Opened {
        board: search.board,
        board_hz: search.connection.map(|link| link.highest_rate_hz(&shapes)),
        applied: Readback {
            frame_rate_hz: request.hardware.frame_rate_hz,
            pulse_width_us: request.hardware.pulse_width_us,
            cameras: applied,
        },
        cameras: facts,
        generator: generator.ok_or_else(|| CameraError::failed("no camera was requested"))?,
        warnings: Vec::new(),
    };
    if let Some((name, hz)) = script.acquisition_limit_hz
        && let Some(camera) = opened.cameras.get_mut(&name)
    {
        camera.highest_acquisition_rate_hz = hz;
        let exposure_us = opened.applied.cameras[&camera.serial]
            .settings
            .exposure_time_us;
        if let Err(error) = camera
            .limits(exposure_us)
            .check(name, opened.applied.frame_rate_hz)
        {
            return Err(opened.refused(CameraError::failed(error)));
        }
    }
    Ok((opened, cameras))
}

impl SimulatedCameras {
    fn new(hardware: Hardware, opened: &Opened, cameras: BTreeMap<CameraName, Camera>) -> Self {
        // Drawing a whole image takes too long during a capture.
        let streams = cameras.iter().map(|(&name, camera)| {
            let buffers = opened.cameras[&name].driver_buffers as usize;
            let stream = Stream {
                free_buffers: vec![picture::new_buffer(name, camera.shape); buffers],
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
            timings: matches!(
                hardware.script.pace,
                Pace::Measured | Pace::Measured150 | Pace::MeasuredCadence
            )
            .then(|| Mutex::new(Timings::new(cameras.len()))),
            cameras,
            hardware,
        }
    }

    /// Everything that happened until now has its effect in the result.
    fn state(&self) -> MutexGuard<'_, State> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let now = MonotonicNanos::now().0;
        if self.hardware.script.pace.follows_clock() && state.pulses_running() {
            let generator = &mut state.generator;
            let passed = now.saturating_sub(generator.started_ns) as f64;
            generator.sent = generator.base + (passed / self.period_ns) as u64;
        }
        if state.acquiring {
            for (&name, camera) in &self.cameras {
                self.receive(name, camera, &mut state, now);
            }
        }
        let settled = |at: Instant| at.elapsed() >= LOST_AFTER_STOP;
        if state.stopped_at.is_some_and(settled) {
            state.stopped_at = None;
            for incident in &self.hardware.script.incidents {
                if let Incident::LostAfterStop { camera } = incident
                    && let Some(stream) = state.streams.get_mut(camera)
                {
                    stream.lose_image();
                }
            }
        }
        state
    }

    fn has(&self, incident: &Incident) -> bool {
        self.hardware.script.incidents.contains(incident)
    }

    fn foreign_clock_delay(&self) -> Option<Duration> {
        let script = &self.hardware.script;
        if !script.pace.follows_clock() {
            return None;
        }
        script.incidents.iter().find_map(|incident| match incident {
            Incident::ForeignPulses => Some(Duration::ZERO),
            Incident::DelayedForeignPulses { by } => Some(*by),
            _ => None,
        })
    }

    /// Moves the images that have arrived into the buffers of the driver.
    fn receive(&self, name: CameraName, camera: &Camera, state: &mut State, now: u64) {
        let State {
            generator, streams, ..
        } = state;
        let Some(stream) = streams.get_mut(&name) else {
            return;
        };
        if let Some(transferred_ns) = stream.stray_at.take_if(|at| *at <= now) {
            stream.number += 1;
            stream.waiting.push_back(Arrived {
                pulse: stream.pulse,
                number: stream.number,
                transferred_ns,
            });
        }
        while stream.pulse < generator.sent {
            let pulse = stream.pulse + 1;
            let (mut skipped, mut lost, mut late) = (false, false, Duration::ZERO);
            let mut link_errors = 0;
            for incident in &self.hardware.script.incidents {
                match *incident {
                    Incident::SkippedPulse { camera, pulse: at } => {
                        let packet_lost = (camera, at) == (name, pulse);
                        stream.trigger_acks_missing += u64::from(packet_lost);
                        skipped |= packet_lost;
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
                    Incident::LinkErrors { camera, per_pulse } if camera == name => {
                        link_errors += per_pulse;
                    }
                    Incident::HalfRate => skipped |= pulse.is_multiple_of(2),
                    Incident::LateImage { .. }
                    | Incident::StrayImage { .. }
                    | Incident::ForeignPulses
                    | Incident::DelayedForeignPulses { .. }
                    | Incident::LostAfterStop { .. }
                    | Incident::ShortImage { .. }
                    | Incident::CorruptImage { .. }
                    | Incident::NoPulseCount
                    | Incident::LinkErrors { .. }
                    | Incident::SlowPulseCount { .. } => {}
                }
            }
            let after_start = (pulse - generator.base) as f64 * self.period_ns;
            let transferred_ns = generator.started_ns
                + after_start as u64
                + camera.transfer_ns
                + jitter_ns(name, pulse)
                + late.as_nanos() as u64;
            let on_its_way = self.hardware.script.pace.follows_clock() && transferred_ns > now;
            if !skipped && on_its_way {
                return;
            }
            stream.pulse = pulse;
            stream.link_errors += link_errors;
            if skipped {
                continue;
            }
            if lost || stream.waiting.len() >= stream.free_buffers.len() {
                stream.lose_image();
                continue;
            }
            stream.number += 1;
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
        let room = |stream: &Stream| stream.waiting.len() + stream.held < AHEAD;
        let possible = self.hardware.script.pace == Pace::WhenTaken
            && (state.generator.running || self.has(&Incident::ForeignPulses))
            && state.streams.values().all(room);
        state.generator.sent += u64::from(possible);
        possible
    }
}

impl Stream {
    fn lose_image(&mut self) {
        self.number += 1;
        self.lost += 1;
        self.lost_on_board += 1;
    }
}

/// The transfer of an image ends up to twice [`JITTER_NS`] later than it could, in a
/// way that is the same in every run.
fn jitter_ns(camera: CameraName, pulse: u64) -> u64 {
    let mixed = (pulse * 8 + camera as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (mixed >> 32) % (2 * JITTER_NS + 1)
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

    const SUPPORTS_COPY_TIMING: bool = true;

    fn measure_copies(&self) -> bool {
        self.timings.is_some()
    }

    fn copied_group(
        &self,
        capture: u64,
        timing: DeliveryTiming,
        frames: &BTreeMap<CameraName, Frame>,
    ) {
        if let Some(timings) = &self.timings {
            timings
                .try_lock()
                .expect("only the delivery thread records timings")
                .record(capture, timing, frames);
        }
    }

    fn start_acquisition(&self) -> Result<(), CameraError> {
        self.hardware.call(Step::StartAcquisition, || {
            let mut state = self.state();
            if state.acquiring || state.generator.running {
                return Err(CameraError::failed(
                    "acquisition starts while it runs or while pulses come",
                ));
            }
            state.acquiring = true;
            state.capture_began = Some(Instant::now());
            if let Some(delay) = self.foreign_clock_delay() {
                state.generator.start_clock(delay);
                state.generator.foreign = true;
            }
            let sent = state.generator.sent;
            for (&camera, stream) in &mut state.streams {
                *stream = Stream {
                    pulse: sent,
                    free_buffers: std::mem::take(&mut stream.free_buffers),
                    lost_on_board: stream.lost_on_board,
                    trigger_acks_missing: stream.trigger_acks_missing,
                    link_errors: stream.link_errors,
                    ..Stream::default()
                };
                for incident in &self.hardware.script.incidents {
                    if let Incident::StrayImage { camera: of, after } = *incident
                        && of == camera
                    {
                        stream.stray_at = Some(MonotonicNanos::now().0 + after.as_nanos() as u64);
                    }
                }
            }
            Ok(())
        })
    }

    fn stop_acquisition(&self) -> Result<(), CameraError> {
        self.hardware.call(Step::StopAcquisition, || {
            let mut state = self.state();
            if state.streams.values().any(|stream| stream.held > 0) {
                return Err(CameraError::failed("images are held"));
            }
            state.acquiring = false;
            Ok(())
        })
    }

    fn start_triggers(&self) -> Result<(), CameraError> {
        self.hardware.call(Step::StartTriggers, || {
            let mut state = self.state();
            if !state.acquiring {
                return Err(CameraError::failed("pulses start without acquisition"));
            }
            state.stopped_at = None;
            // The first source to start owns this acquisition's clock. Never
            // reset the transfer times of images already on their way.
            if !state.pulses_running() {
                state.generator.start_clock(Duration::ZERO);
                state.generator.foreign = false;
            }
            state.generator.running = true;
            self.hardware.board.note(PULSES_ON);
            Ok(())
        })
    }

    fn stop_triggers(&self) -> Result<(), CameraError> {
        self.hardware.call(Step::StopTriggers, || {
            let mut state = self.state();
            if state.generator.running {
                state.generator.running = false;
                state.stopped_at = Some(Instant::now());
            }
            self.hardware.board.note(PULSES_OFF);
            Ok(())
        })
    }

    fn wait_image(
        &self,
        camera: CameraName,
        deadline: Instant,
    ) -> Result<Option<SimulatedImage<'_>>, FailedImage> {
        let shape = match self.cameras.get(&camera) {
            Some(camera) => camera.shape,
            None => return Err(CameraError::failed("there is no such camera").into()),
        };
        let taken = self.state().streams.get(&camera).map_or(0, |s| s.taken);
        let step = Step::WaitImage { camera, taken };
        self.hardware.call(step, || Ok(()))?;
        loop {
            let mut state = self.state();
            if !state.acquiring {
                return Err(CameraError::failed("acquisition is stopped").into());
            }
            let mut arrived = None;
            let mut requested = false;
            let mut last_receipt = None;
            if let Some(stream) = state.streams.get_mut(&camera)
                && let Some(image) = stream.waiting.pop_front()
            {
                if let Some(timings) = &self.timings {
                    timings
                        .try_lock()
                        .expect("only the delivery thread records timings")
                        .arrived(
                            camera,
                            stream.waiting.len(),
                            std::mem::take(&mut stream.empty_polls),
                        );
                }
                if self.hardware.script.pace == Pace::MeasuredCadence {
                    stream.last_receipt = Some(Instant::now());
                }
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
                if self.timings.is_some() {
                    let stream = state.streams.get_mut(&camera).expect("known camera");
                    stream.empty_polls += 1;
                    last_receipt = stream.last_receipt;
                }
                requested = self.request_pulse(&mut state);
            }
            drop(state);
            if let Some((pulse, facts, buffer)) = arrived {
                let mut pixels = buffer.unwrap_or_else(|| picture::new_buffer(camera, shape));
                picture::deliver(
                    &mut pixels,
                    camera,
                    pulse + self.hardware.picture_offset,
                    shape,
                );
                // Dropping it gives the buffer back if the script lets this fail.
                let image = SimulatedImage {
                    cameras: self,
                    camera,
                    pulse,
                    facts,
                    pixels,
                };
                if self.has(&Incident::CorruptImage { camera, pulse }) {
                    return Err(FailedImage {
                        number: Some(facts.number),
                        status: ImageStatus::Corrupt,
                        error_code: Some(TRANSFER_ERROR),
                        error: CameraError::failed("the transfer damaged the image"),
                    });
                }
                let step = Step::TakeImage { camera, pulse };
                return Ok(self.hardware.call(step, || Ok(Some(image)))?);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            if !requested {
                let interval = match (self.hardware.script.pace, last_receipt) {
                    (Pace::Measured150, _) => Duration::from_micros(150),
                    (Pace::MeasuredCadence, Some(previous)) => cadence_sleep(
                        now.duration_since(previous),
                        Duration::from_nanos(self.period_ns as u64),
                    ),
                    _ => POLL_INTERVAL,
                };
                thread::sleep(interval.min(deadline - now));
            }
        }
    }

    fn waiting_images(&self, camera: CameraName) -> Result<u64, CameraError> {
        self.hardware.call(Step::ReadWaitingImages { camera }, || {
            let state = self.state();
            let stream = state.streams.get(&camera);
            Ok(stream.map_or(0, |stream| stream.waiting.len() as u64))
        })
    }

    fn lost_images(&self, camera: CameraName) -> Result<u64, CameraError> {
        self.hardware.call(Step::ReadLostImages { camera }, || {
            let state = self.state();
            Ok(state.streams.get(&camera).map_or(0, |stream| stream.lost))
        })
    }

    fn pulse_count(&self) -> Result<u64, CameraError> {
        self.hardware.call(Step::ReadPulseCount, || {
            let state = self.state();
            let is_running = state.pulses_running();
            if is_running && self.has(&Incident::NoPulseCount) {
                return Err(CameraError::failed("the counter cannot be read now"));
            }
            let sent = state.generator.sent;
            drop(state);
            for incident in &self.hardware.script.incidents {
                if let Incident::SlowPulseCount { by } = *incident
                    && is_running
                {
                    thread::sleep(by);
                }
            }
            Ok((FIRST_PULSE_COUNT + sent) % (1 << 16))
        })
    }

    fn counters(&self, camera: CameraName) -> CameraCounters {
        // A counter that cannot be read is not an error of the whole report.
        let counters = self.hardware.call(Step::ReadCounters, || {
            let pulses = CounterReading::Value(self.pulse_count()?);
            let state = self.state();
            let count = CounterReading::Value;
            let stream = state.streams.get(&camera);
            let of_generator = |reading: CounterReading| {
                if camera == self.generator {
                    reading
                } else {
                    count(0).of_idle_generator()
                }
            };
            Ok(CameraCounters {
                packet_buffer_overflows: count(0),
                frames_lost: count(stream.map_or(0, |stream| stream.lost_on_board)),
                frames_corrupt: count(0),
                trigger_acks_missing: count(stream.map_or(0, |stream| stream.trigger_acks_missing)),
                triggers_skipped: count(0),
                errors_corrected: count(0),
                errors_uncorrected: count(0),
                crc_errors: count(0),
                period_limit_exceeded: count(0),
                pulses_in: count(0),
                pulses_out: of_generator(pulses),
                missed_triggers: of_generator(count(0)),
                missing_response: of_generator(count(0)),
            })
        });
        counters.unwrap_or_else(CameraCounters::unavailable)
    }

    fn link_errors(&self, camera: CameraName) -> Result<LinkErrorCounts, CameraError> {
        self.hardware.call(Step::ReadLinkErrors { camera }, || {
            let state = self.state();
            // An image that waits in the driver has crossed the connection.
            let is_busy = |stream: &Stream| stream.pulse < state.generator.sent;
            if state.pulses_running() || state.streams.values().any(is_busy) {
                let text = "the counters of a camera are read while triggers or images come";
                return Err(CameraError::failed(text));
            }
            let errors = state
                .streams
                .get(&camera)
                .map_or(0, |stream| stream.link_errors);
            // Each camera has seen other cables before.
            let count = 1000 * (camera as u64 + 1) + errors;
            Ok([("SimulatedErrors".to_owned(), Ok(count))].into())
        })
    }

    fn front_input(&self) -> Result<bool, CameraError> {
        self.hardware.call(Step::ReadFrontInput, || {
            let began = self.state().capture_began;
            let passed = began.map_or(Duration::ZERO, |began| began.elapsed());
            if let Some(flutter) = self.hardware.script.front_input_flutter {
                let changes = passed.as_nanos() / flutter.as_nanos().max(1);
                return Ok(!changes.is_multiple_of(2));
            }
            let levels = self.hardware.script.front_input.iter();
            let current = levels.take_while(|(from, _)| *from <= passed).last();
            Ok(current.is_some_and(|&(_, high)| high))
        })
    }

    fn set_acknowledgement(&self, high: bool) -> Result<(), CameraError> {
        let (step, line) = if high {
            (Step::RaiseAcknowledgement, ACKNOWLEDGEMENT_HIGH)
        } else {
            (Step::LowerAcknowledgement, ACKNOWLEDGEMENT_LOW)
        };
        self.hardware.call(step, || {
            self.hardware.board.note(line);
            Ok(())
        })
    }

    fn ground_trigger_output(&self) -> Result<(), CameraError> {
        self.hardware.call(Step::GroundTriggerOutput, || {
            self.hardware.board.note(TRIGGER_OUTPUT_LOW);
            Ok(())
        })
    }

    fn close(self) -> Result<(), CameraError> {
        self.hardware.close()?;
        if let Some(timings) = self.timings {
            let state = self
                .state
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner);
            if state.acquiring || state.pulses_running() {
                return Err(CameraError::failed(
                    "acquisition still active after timing trial",
                ));
            }
            let board = self.hardware.script.board.as_deref().ok_or_else(|| {
                CameraError::failed("timing trial requires a simulated board file")
            })?;
            timings
                .into_inner()
                .map_err(|_| CameraError::failed("delivery timing interrupted"))?
                .save(std::path::Path::new(board))
                .map_err(|error| CameraError::failed(format_args!("delivery timings: {error}")))?;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct SimulatedImage<'a> {
    cameras: &'a SimulatedCameras,
    camera: CameraName,
    pulse: u64,
    facts: ImageFacts,
    pixels: Vec<u8>,
}

impl CapturedImage for SimulatedImage<'_> {
    fn facts(&self) -> ImageFacts {
        self.facts
    }

    fn pixels(&self) -> &[u8] {
        let (camera, pulse) = (self.camera, self.pulse);
        let missing = self.cameras.has(&Incident::ShortImage { camera, pulse });
        &self.pixels[usize::from(missing)..]
    }

    fn release(self) -> Result<(), CameraError> {
        let (camera, pulse) = (self.camera, self.pulse);
        let step = Step::ReleaseImage { camera, pulse };
        self.cameras.hardware.call(step, || Ok(()))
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

#[cfg(test)]
mod cadence_tests {
    use super::*;

    #[test]
    fn cadence_sleep_is_short_only_near_the_expected_image() {
        let sleep = |us| cadence_sleep(Duration::from_micros(us), Duration::from_millis(5));
        assert_eq!(sleep(0), POLL_INTERVAL);
        assert_eq!(sleep(4500), Duration::from_micros(150));
        for us in [4650, 5000, 5200] {
            assert_eq!(sleep(us), Duration::from_micros(10));
        }
        assert_eq!(sleep(5201), POLL_INTERVAL);
        assert_eq!(sleep(u64::MAX), POLL_INTERVAL);
    }
}
