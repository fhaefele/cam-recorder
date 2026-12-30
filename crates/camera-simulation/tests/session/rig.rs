//! A whole session: a camera process, a run directory with its log, and an operator.

use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant, SystemTime},
};

use cam_recorder_camera_protocol::{OpenRequest, Opened};
use cam_recorder_camera_simulation::{Board, Incident, Pace, PlannedFault, Script, sample};
use cam_recorder_camera_supervisor::{
    CameraProcess, CameraProgram, Event as CameraEvent, Limits as CameraLimits, Supervisor,
};
use cam_recorder_config::DeclaredSession;
use cam_recorder_events::{
    AcknowledgementRoute, Capacity, Event, EventBody, FrontGpio, HardwareConfiguration, Machine,
    RouteDetails, SessionLog, SessionStart, Startup,
};
use cam_recorder_images::ImagePool;
use cam_recorder_model::{CameraName, PixelFormat, RunId};
use cam_recorder_output::RunDirectory;
use cam_recorder_recording::{Recording, Samples};
use cam_recorder_requests::{
    Input, MonotonicNanos as RequestTime, RecordingRequest, RequestSource, StopCause, StopRequest,
};
use cam_recorder_run_report::{Outcome as RunOutcome, RequestState, RunReport};
use cam_recorder_session::{EventSink, Limits, Outcome, Plan, PlanError, Revision, Session};
use tempfile::TempDir;

pub const PROGRAM: &str = env!("CARGO_BIN_EXE_cam-recorder-camera-simulation");
/// The file in which the simulated board shows its state.
const BOARD: &str = "board";
/// No test waits that long unless it fails.
pub const PATIENCE: Duration = Duration::from_secs(20);

/// What a test can choose about its session.
#[derive(Clone)]
pub struct Setup {
    pub incidents: Vec<Incident>,
    pub faults: Vec<PlannedFault>,
    pub front_input: Vec<(Duration, bool)>,
    pub cameras: usize,
    pub pixel_format: PixelFormat,
    /// Whether all images have the same size.
    pub is_equal: bool,
    pub rate_hz: u32,
    pub pre: u32,
    pub post: u32,
    pub capacity: u32,
    pub auto_recovery: bool,
    pub keyboard: bool,
    pub front: bool,
    pub limits: Limits,
    pub camera_limits: CameraLimits,
    pub pulse_ms: u32,
    /// Slots of the image pool in addition to those that the recordings need.
    pub spare_slots: u32,
    /// The session panics at the first event with this name.
    pub panic_at: Option<&'static str>,
    /// The log takes no more events from the first one with this name on.
    pub log_full_at: Option<&'static str>,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            incidents: Vec::new(),
            faults: Vec::new(),
            front_input: Vec::new(),
            cameras: 2,
            pixel_format: PixelFormat::Mono12,
            is_equal: false,
            rate_hz: 200,
            pre: 5,
            post: 10,
            capacity: 2,
            auto_recovery: false,
            keyboard: true,
            front: false,
            limits: Limits::default(),
            camera_limits: CameraLimits::default(),
            pulse_ms: 5,
            spare_slots: 100,
            panic_at: None,
            log_full_at: None,
        }
    }
}

/// How a session went.
pub struct Done {
    pub outcome: Outcome,
    pub events: Vec<Event>,
    pub report: RunReport,
    pub board: Board,
    /// Slots of the image pool that somebody still holds.
    pub leased_slots: u32,
    root: Option<TempDir>,
}

/// Keeps the log and tells the operator what happens.
struct Sink<'a> {
    /// The name of the event at which it panics once.
    panic_at: Option<&'static str>,
    /// The name of the first event that it cannot write.
    full_at: Option<&'static str>,
    is_full: bool,
    log: &'a SessionLog,
    copy: Sender<Event>,
}

impl EventSink for Sink<'_> {
    fn append(&mut self, event: &Event) {
        if self.panic_at == Some(event.body.name()) {
            self.panic_at = None;
            panic!("a synthetic mistake");
        }
        self.is_full |= self.full_at == Some(event.body.name());
        if self.is_full {
            return;
        }
        let _ = self.log.append(event);
        let _ = self.copy.send(event.clone());
    }

    fn failure(&mut self) -> Option<String> {
        if self.is_full {
            return Some("a synthetic full disk".into());
        }
        self.log.failure().map(|failure| failure.to_string())
    }
}

/// Somebody who watches the session and asks for things.
pub struct Operator {
    inputs: Sender<Input>,
    events: Receiver<Event>,
    seen: RefCell<Vec<Event>>,
    pub directory: PathBuf,
    pub camera_process: u32,
}

impl Operator {
    pub fn press(&self) {
        self.send(Input::Request(RecordingRequest {
            source: RequestSource::Keyboard,
            detected: RequestTime::now(),
        }));
    }

    pub fn stop(&self, cause: StopCause) {
        self.send(Input::Stop(StopRequest {
            cause,
            detected: RequestTime::now(),
        }));
    }

    pub fn send(&self, input: Input) {
        self.inputs.send(input).unwrap();
    }

    /// Waits for the next event for which this holds.
    pub fn wait_until(&self, what: &str, is_it: impl Fn(&EventBody) -> bool) -> Event {
        let give_up = Instant::now() + PATIENCE;
        loop {
            let rest = give_up.saturating_duration_since(Instant::now());
            let Ok(event) = self.events.recv_timeout(rest) else {
                let seen = self.seen.borrow();
                let seen: Vec<_> = seen.iter().map(Event::to_json).collect();
                panic!("{what} did not happen:\n{}", seen.join("\n"));
            };
            self.seen.borrow_mut().push(event.clone());
            if is_it(&event.body) {
                return event;
            }
        }
    }

    pub fn wait_for(&self, name: &str) -> Event {
        self.wait_until(name, |body| body.name() == name)
    }

    /// Asks for recordings faster than the session can refuse them.
    pub fn press_until(&self, name: &str) {
        let give_up = Instant::now() + PATIENCE;
        while !self
            .events
            .try_iter()
            .any(|event| event.body.name() == name)
        {
            assert!(Instant::now() < give_up, "{name} did not happen");
            for _ in 0..300 {
                self.press();
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    pub fn wait_until_armed(&self) {
        self.wait_until(
            "armed",
            |body| matches!(body, EventBody::Lifecycle(event) if event.state.as_str() == "armed"),
        );
    }

    /// Makes a recording and waits for its result.
    pub fn record(&self) {
        self.wait_until_armed();
        self.press();
        self.wait_for("writer-complete");
    }
}

impl Setup {
    pub(super) fn toml(&self, takes: &Path) -> String {
        let mut text = format!(
            "schema_version = 2\n\
             [hardware]\nboard_serial = \"SYN-BOARD\"\nframe_rate_hz = {}\npulse_width_us = 20\n\
             [camera]\npixel_format = \"{}\"\nexposure_time_us = 300\n\
             [recording]\ndirectory = \"{}\"\npre_trigger_frames = {}\n\
             post_trigger_frames = {}\nrecording_capacity = {}\nfilename = \"take\"\n\
             keyboard_enabled = {}\nfront_gpio_enabled = {}\nfront_gpio_debounce_ms = 2\n\
             acknowledgement_pulse_ms = {}\nauto_recovery = {}\n",
            self.rate_hz,
            self.pixel_format.name(),
            takes.display(),
            self.pre,
            self.post,
            self.capacity,
            self.keyboard,
            self.front,
            self.pulse_ms,
            self.auto_recovery,
        );
        for (index, camera) in CameraName::ALL.into_iter().take(self.cameras).enumerate() {
            text += &format!(
                "[{camera}]\nhardware_id = \"SYN-{}\"\nroi = [16, 8, 40, {}]\n",
                index + 1,
                if self.is_equal { 20 } else { 20 + index }
            );
        }
        text
    }

    fn supervisor(&self, base: &Path) -> Supervisor {
        let board = base.join(BOARD);
        let device = base.join("device");
        fs::write(&device, "").unwrap();
        let program = CameraProgram {
            path: PROGRAM.into(),
            arguments: vec![
                Script {
                    pace: Pace::RealTime,
                    incidents: self.incidents.clone(),
                    faults: self.faults.clone(),
                    front_input: self.front_input.clone(),
                    board: Some(board.to_str().unwrap().to_owned()),
                    ..Script::default()
                }
                .into_argument()
                .into(),
            ],
            environment: vec![],
        };
        Supervisor::new(program, &device, self.camera_limits.clone()).unwrap()
    }

    /// Runs a session. `operate` runs beside it and has to end it.
    pub fn run(self, operate: impl FnOnce(&Operator) + Send + 'static) -> Done {
        let root = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(root.path()).unwrap();
        let mut done = self.run_in(&base, operate);
        done.root = Some(root);
        done
    }

    /// Why no session is possible if the settings are loaded again after the cameras were
    /// opened, and `edit` has changed them in the meantime.
    pub fn refusal(self, edit: impl Fn(&str) -> String) -> PlanError {
        let root = tempfile::tempdir().unwrap();
        let takes = fs::canonicalize(root.path()).unwrap().join("takes");
        let mut supervisor = self.supervisor(root.path());
        let mut process = supervisor.start().unwrap();
        let parse = |text: &str| {
            let declared = DeclaredSession::parse(text.as_bytes()).unwrap();
            declared.with_directory(&takes).unwrap()
        };
        let text = self.toml(&takes);
        let opened = open(&mut process, OpenRequest::from(parse(&text).settings()));
        let requested = parse(&edit(&text));
        let applied = requested.applied(&opened.applied).unwrap();
        let plan = Plan {
            revision: Revision::new(0, requested, applied).unwrap(),
            run_id: RunId::from_bytes([7; 16]),
            opened,
            route: route(),
            writer_threads: NonZeroUsize::MIN,
            limits: self.limits.clone(),
        };
        let mut run = RunDirectory::create(&takes, SystemTime::now()).unwrap();
        let log = SessionLog::start(run.create_log().unwrap()).unwrap();
        let refusal = Session::new(plan, run, &process, &log).err();
        process.finish();
        refusal.expect("the session was accepted")
    }

    /// The same as [`run`](Self::run) with files that stay in `base`.
    pub fn run_in(self, base: &Path, operate: impl FnOnce(&Operator) + Send + 'static) -> Done {
        let takes = base.join("takes");
        let mut supervisor = self.supervisor(base);
        let mut process = supervisor.start().unwrap();

        let declared = DeclaredSession::parse(self.toml(&takes).as_bytes()).unwrap();
        let requested = declared.with_directory(&takes).unwrap();
        let request = OpenRequest::from(requested.settings());
        let opened = open(&mut process, request.clone());
        let applied = requested.applied(&opened.applied).unwrap();
        let window = self.capacity * (self.pre + self.post) + self.pre;
        let slots = window + self.spare_slots;
        let layout = request.slot_layout(&opened.applied).unwrap();
        let pool = ImagePool::allocate(layout, slots.try_into().unwrap(), 1 << 32).unwrap();
        process.hand_over(pool).unwrap();

        let mut run = RunDirectory::create(&takes, SystemTime::now()).unwrap();
        let directory = run.path().to_owned();
        let log = SessionLog::start(run.create_log().unwrap()).unwrap();
        let saved = run.save_settings(0, applied.effective_toml()).unwrap();
        let run_id = RunId::from_bytes([7; 16]);
        let route = route();
        let json = |text: &str| serde_json::from_str(text).unwrap();
        let recording = &applied.settings().recording;
        let name = directory.to_str().unwrap().to_owned();
        let begin = [
            EventBody::SessionStart(SessionStart {
                configuration_path: "/etc/synthetic.toml".into(),
                run_directory: name.clone(),
            }),
            EventBody::Startup(Box::new(Startup {
                writer_helpers_per_worker: None,
                configuration_path: "/etc/synthetic.toml".into(),
                run_directory: name,
                run_id: run_id.to_string(),
                filename_template: recording.filename.as_str().into(),
                configuration_sha256: applied.sha256().into(),
                effective_configuration_path: saved.path.to_str().unwrap().into(),
                camera_count: self.cameras as u64,
                capacity: Capacity {
                    recording_capacity: u64::from(self.capacity).try_into().unwrap(),
                    outstanding_segments: 0,
                },
                frame_rate_hz: Some(applied.settings().hardware.frame_rate_hz),
                pre_trigger_frames: self.pre.into(),
                post_trigger_frames: self.post.into(),
                keyboard_binding: self
                    .keyboard
                    .then(|| recording.keyboard_binding.as_str().into()),
                front_gpio_enabled: self.front,
                resolved_configuration: json(applied.canonical_json()),
                requested_configuration: json(requested.canonical_json()),
                requested_configuration_sha256: requested.sha256().into(),
                machine: Machine {
                    node: "synthetic".into(),
                    platform: "synthetic".into(),
                    cpu_count: None,
                },
            })),
            EventBody::HardwareConfiguration(HardwareConfiguration {
                board: Default::default(),
                camera_ids: (1..=self.cameras)
                    .map(|index| format!("SYN-{index}"))
                    .collect(),
                ports: Default::default(),
                grab_strategy: "every-image".into(),
                cameras: Default::default(),
            }),
            EventBody::AcknowledgementStartup(route.clone()),
        ];

        let (copy, events) = mpsc::channel();
        let (inputs, received) = mpsc::channel();
        let plan = Plan {
            revision: Revision::new(0, requested, applied).unwrap(),
            run_id,
            opened,
            route,
            writer_threads: NonZeroUsize::new(2).unwrap(),
            limits: self.limits.clone(),
        };
        let sink = Sink {
            panic_at: self.panic_at,
            full_at: self.log_full_at,
            is_full: false,
            log: &log,
            copy,
        };
        let mut session = Session::new(plan, run, &process, sink).unwrap();
        for body in begin {
            session.announce(body);
        }
        let operator = Operator {
            inputs,
            events,
            seen: RefCell::default(),
            directory: directory.clone(),
            camera_process: process.id(),
        };
        let operating = thread::spawn(move || {
            operate(&operator);
            operator
        });
        let ended = session.capture(process, &received);
        let clean_up = supervisor.settle();
        let outcome = session.finish(&ended, clean_up).outcome;
        let operator = operating.join().unwrap();
        let mut events = operator.seen.into_inner();
        events.extend(operator.events.try_iter());
        let closed = log.close(PATIENCE);
        assert!(closed.failure.is_none(), "{:?}", closed.failure);
        let pool = ended.process.pool.as_ref();
        Done {
            outcome,
            events,
            report: RunReport::new(&directory),
            board: Board::read(&base.join(BOARD)).unwrap_or_default(),
            leased_slots: pool.map_or(0, |pool| pool.usage().retained),
            root: None,
        }
    }
}

fn open(process: &mut CameraProcess<'_>, request: OpenRequest) -> Opened {
    process.open(request).unwrap();
    let give_up = Instant::now() + PATIENCE;
    loop {
        match process.next(give_up).unwrap() {
            Some(CameraEvent::Opened(opened)) => return opened.unwrap(),
            Some(_) => {}
            None => panic!("the cameras were not opened"),
        }
    }
}

fn route() -> AcknowledgementRoute {
    AcknowledgementRoute {
        validated: true,
        details: RouteDetails {
            adapter: "synthetic".into(),
            gpio: FrontGpio {
                signal_mode: "single-ended".into(),
                input_bias: "pull-up".into(),
                output_inversion: "inverted".into(),
                front_gpi1_high: true,
                front_gpo1_source: "GPO1".into(),
            },
        },
    }
}

impl Done {
    /// The names of all events, in their order.
    pub fn names(&self) -> Vec<&'static str> {
        self.events.iter().map(|event| event.body.name()).collect()
    }

    pub fn position(&self, what: &str, is_it: impl Fn(&EventBody) -> bool) -> usize {
        let position = self.events.iter().position(|event| is_it(&event.body));
        position.unwrap_or_else(|| panic!("no {what} in:\n{}", self.log()))
    }

    pub fn count(&self, name: &str) -> usize {
        self.names().iter().filter(|one| **one == name).count()
    }

    pub fn log(&self) -> String {
        let lines: Vec<_> = self.events.iter().map(Event::to_json).collect();
        lines.join("\n")
    }

    /// Checks everything that has to hold for every session, whatever went wrong in it:
    /// the report about the run agrees with the session, no image is wrong, no slot is lost,
    /// and the outputs are off or the operator is told that they may not be.
    pub fn assert_sound(&self) {
        let summary = &self.outcome.summary;
        let states = [
            (RequestState::Valid, summary.saved_valid),
            (RequestState::Invalid, summary.saved_invalid),
            (RequestState::Incomplete, summary.incomplete),
            (RequestState::Failed, summary.publication_failures),
        ];
        for (state, count) in states {
            let text = self.report.text();
            assert_eq!(self.report.count(state), count, "{text}\n{}", self.log());
        }
        let is_good = |outcome| matches!(outcome, RunOutcome::Complete | RunOutcome::Explained);
        let (text, outcome) = (self.report.text(), self.report.outcome());
        assert!(is_good(outcome), "{text}\n{}", self.log());
        for path in &self.outcome.recordings {
            assert_images(Path::new(path));
        }
        let last = self.events.last().unwrap();
        assert_eq!(last.body.name(), "shutdown-complete");
        assert_eq!(self.leased_slots, 0);
        let problem = self.outcome.problem.as_ref();
        let is_told = problem.is_some_and(|problem| problem.message.contains("outputs"));
        assert!(self.board.is_safe() || is_told, "{:?}", self.board);
    }

    /// The frame IDs of a recording by the serial number of the camera.
    pub fn frame_ids(&self, recording: usize) -> BTreeMap<String, Vec<u64>> {
        let path = Path::new(&self.outcome.recordings[recording]);
        let recording = Recording::open(path).unwrap();
        let cameras = recording.contents().cameras.iter();
        let ids = cameras.map(|camera| {
            let id = camera.hardware_id.clone().unwrap();
            (id, camera.frame_ids.clone().unwrap())
        });
        ids.collect()
    }
}

/// Compares every sample of a published recording with the picture that the camera made for a
/// pulse. The images of a valid one are those of consecutive pulses, the same for all cameras.
pub fn assert_images(path: &Path) {
    let recording = Recording::open(path).unwrap();
    assert!(recording.is_published(), "{}", path.display());
    let mut all_pulses = Vec::new();
    for (index, camera) in recording.contents().cameras.iter().enumerate() {
        let name: CameraName = camera.name.parse().unwrap();
        let images = camera.stored_images.as_ref().unwrap();
        let width = images.width as usize;
        let format = camera.pixel_format().unwrap();
        let mut pulses = Vec::new();
        for image in 0..images.count {
            let samples = match recording.read_image(index, image).unwrap() {
                Samples::Sixteen(samples) => samples,
                Samples::Eight(samples) => samples.into_iter().map(u16::from).collect(),
            };
            // The picture begins with the camera and the number of the pulse.
            let digits = samples[1..5].iter().rev();
            let pulse = digits.fold(0, |pulse, digit| pulse << 8 | u64::from(*digit));
            let expected =
                (0..samples.len()).map(|at| sample(name, pulse, at % width, at / width, format));
            assert!(
                samples.iter().copied().eq(expected),
                "{} {name} {pulse}",
                path.display()
            );
            pulses.push(pulse);
        }
        all_pulses.push(pulses);
    }
    if recording.contents().valid() == Some(true) {
        let first = all_pulses[0][0];
        for pulses in all_pulses {
            assert!(
                pulses.iter().copied().eq((first..).take(pulses.len())),
                "{pulses:?}"
            );
        }
    }
}

enum Attempt {
    ChangedExport,
    ChangedConnector,
    ChangedGain,
    Cancelled,
    Unannounced,
    StaleOpening,
    StaleTerminal,
    BeforeOpen,
    FailedStartCleanup,
    ProcessDeath { contradiction: bool },
}

#[test]
fn the_plan_and_each_restart_must_match_their_own_process() {
    replacement(Attempt::ChangedGain);
    replacement(Attempt::ChangedExport);
    replacement(Attempt::ChangedConnector);
}

#[test]
fn cancelling_during_an_open_prevents_restart_without_a_hardware_error() {
    replacement(Attempt::Cancelled);
}

#[test]
fn a_replacement_must_be_announced_before_restart() {
    replacement(Attempt::Unannounced);
}

#[test]
fn an_earlier_release_cannot_retire_a_live_replacement() {
    replacement(Attempt::StaleOpening);
    replacement(Attempt::StaleTerminal);
}

#[test]
fn a_contradiction_after_lost_delivery_prevents_reuse_even_after_cleanup() {
    for contradiction in [false, true] {
        replacement(Attempt::ProcessDeath { contradiction });
    }
}

#[test]
fn a_failed_start_cleanup_prevents_restart_even_if_close_stops_acquisition() {
    replacement(Attempt::FailedStartCleanup);
}

#[test]
fn a_stop_during_the_greeting_retires_the_unused_process_without_an_open_attempt() {
    replacement(Attempt::BeforeOpen);
}

fn replacement(attempt: Attempt) {
    use cam_recorder_camera_simulation::{Fault, Step};
    use cam_recorder_camera_supervisor::Failure;
    let mut setup = Setup {
        auto_recovery: true,
        incidents: vec![Incident::LostImage {
            camera: CameraName::Camera2,
            pulse: 50,
        }],
        ..Setup::default()
    };
    if matches!(attempt, Attempt::FailedStartCleanup) {
        let fail = |step, text: &str| PlannedFault::new(step, Fault::Fail(text.into())).times(1);
        setup.faults = vec![
            fail(Step::StartTriggers, "start refused"),
            fail(Step::StopAcquisition, "still acquiring"),
        ];
    }
    if matches!(attempt, Attempt::ProcessDeath { .. }) {
        setup.incidents.clear();
        let take = Step::TakeImage {
            camera: CameraName::Camera1,
            pulse: 50,
        };
        setup.faults.push(PlannedFault::new(take, Fault::Crash));
    }
    let root = tempfile::tempdir().unwrap();
    let takes = fs::canonicalize(root.path()).unwrap().join("takes");
    let mut supervisor = setup.supervisor(root.path());
    let mut process = supervisor.start().unwrap();
    let declared = DeclaredSession::parse(setup.toml(&takes).as_bytes()).unwrap();
    let requested = declared.with_directory(&takes).unwrap();
    let mut request = OpenRequest::from(requested.settings());
    let opened = open(&mut process, request.clone());
    let applied = requested.applied(&opened.applied).unwrap();
    let layout = request.slot_layout(&opened.applied).unwrap();
    let pool = ImagePool::allocate(layout, 100_u32.try_into().unwrap(), 1 << 32).unwrap();
    process.hand_over(pool).unwrap();
    let mut run = RunDirectory::create(&takes, SystemTime::now()).unwrap();
    let log = SessionLog::start(run.create_log().unwrap()).unwrap();
    let plan = Plan {
        revision: Revision::new(0, requested, applied).unwrap(),
        run_id: RunId::from_bytes([7; 16]),
        opened: opened.clone(),
        route: route(),
        writer_threads: NonZeroUsize::MIN,
        limits: setup.limits,
    };
    if matches!(attempt, Attempt::ChangedGain) {
        let other = RunDirectory::create(&root.path().join("other"), SystemTime::now()).unwrap();
        let mut stale = plan.clone();
        stale.opened.board.serial.push('0');
        assert!(matches!(
            Session::new(stale, other, &process, &log),
            Err(PlanError::ChangedHardware)
        ));
    }

    let (copy, events) = mpsc::channel();
    let sink = Sink {
        panic_at: None,
        full_at: None,
        is_full: false,
        log: &log,
        copy,
    };
    let mut session = Session::new(plan, run, &process, sink).unwrap();
    session.enable_recovery();
    let (sender, inputs) = mpsc::channel();
    let mut ended = session.capture(process, &inputs);
    if matches!(attempt, Attempt::FailedStartCleanup) {
        let board = Board::read(&root.path().join(BOARD)).unwrap();
        assert_eq!(board.calls(Step::StartAcquisition), 1);
        assert_eq!(board.calls(Step::StopAcquisition), 2);
        assert!(board.closed && board.is_safe());
        let retired = session.retire(&mut ended, supervisor.settle());
        assert!(
            retired.is_err_and(|problem| problem.kind == cam_recorder_events::ErrorType::Hardware)
        );
        assert_eq!(
            session.disposition(),
            cam_recorder_session::Disposition::Stopping
        );
        let report = session.finish_retired();
        assert!(report.outcome.problem.is_some());
        assert!(log.close(PATIENCE).failure.is_none());
        return;
    }
    if let Attempt::ProcessDeath { contradiction } = attempt {
        let cleanup = supervisor.settle().unwrap();
        assert!(cleanup.outputs_are_safe());
        if contradiction {
            // Model a violation seen only while draining the last messages.
            ended.process.failure = Some(Failure::WrongMessage("contradictory close".into()));
        }
        let retired = session.retire(&mut ended, Some(cleanup));
        if contradiction {
            assert!(retired.is_err_and(|problem| problem.message.contains("protocol")));
        } else {
            assert!(retired.unwrap().is_some());
        }
        return;
    }
    let _pool = session
        .retire(&mut ended, supervisor.settle())
        .unwrap()
        .unwrap();
    let mut replacement = supervisor.start().unwrap();
    if matches!(attempt, Attempt::BeforeOpen) {
        sender
            .send(Input::Stop(StopRequest {
                cause: StopCause::CtrlC,
                detected: RequestTime::now(),
            }))
            .unwrap();
        assert_eq!(
            session.service(&inputs),
            cam_recorder_session::Disposition::Stopping
        );
        let mut unused = session.close_before_open(replacement);
        assert!(
            session
                .retire(&mut unused, supervisor.settle())
                .unwrap()
                .is_none()
        );
        let report = session.finish_retired();
        assert!(
            report.outcome.problem.is_none(),
            "{:?}",
            report.outcome.problem
        );
        let cancelled = events
            .try_iter()
            .find_map(|event| match event.body {
                EventBody::RecoveryCancelled(cancelled) => Some(cancelled),
                _ => None,
            })
            .unwrap();
        assert_eq!(cancelled.episode.episode_attempts, 0);
        assert!(log.close(PATIENCE).failure.is_none());
        return;
    }
    if !matches!(attempt, Attempt::Unannounced) {
        session.opening(&replacement).unwrap();
    }
    if matches!(attempt, Attempt::ChangedGain) {
        let camera = request.cameras.values_mut().next().unwrap();
        camera.settings.gain_db += 1.0;
    }
    if matches!(attempt, Attempt::ChangedExport) {
        request.hardware.frame_trigger_output_enabled =
            !request.hardware.frame_trigger_output_enabled;
    }
    if matches!(attempt, Attempt::ChangedConnector) {
        request.front_gpio_board_index += 1;
    }
    let actual = open(&mut replacement, request);
    if matches!(attempt, Attempt::StaleTerminal) {
        session.restart(&actual, &replacement, &route()).unwrap();
    }
    if matches!(attempt, Attempt::Cancelled | Attempt::StaleTerminal) {
        sender
            .send(Input::Stop(StopRequest {
                cause: StopCause::CtrlC,
                detected: RequestTime::now(),
            }))
            .unwrap();
        assert_eq!(
            session.service(&inputs),
            cam_recorder_session::Disposition::Stopping
        );
    }
    if matches!(attempt, Attempt::StaleOpening | Attempt::StaleTerminal) {
        // The original process released the board successfully and gave back its
        // pool. Neither fact proves that the new process has closed the cameras.
        assert!(session.retire(&mut ended, None).is_err());
        let report = session.finish(&ended, None);
        let problem = report.outcome.problem.unwrap();
        assert_eq!(problem.kind, cam_recorder_events::ErrorType::Hardware);
        let EventBody::ShutdownComplete(end) = events.try_iter().last().unwrap().body else {
            panic!("missing shutdown");
        };
        assert_eq!(
            end.stopped.acknowledgement_output,
            cam_recorder_events::AcknowledgementOutput::Unknown
        );
        assert_eq!(end.stopped.frame_triggers_stopped, None);
        replacement.finish();
        assert!(log.close(PATIENCE).failure.is_none());
        return;
    }
    let refused = session
        .restart(&opened, &replacement, &route())
        .unwrap_err();
    match attempt {
        Attempt::ChangedExport | Attempt::ChangedConnector => {
            assert_eq!(actual, opened);
            assert!(matches!(refused, PlanError::ChangedHardware));
            let board = Board::read(&root.path().join(BOARD)).unwrap();
            assert!(!board.pulses_running);
            assert_eq!(
                board.log.iter().filter(|line| *line == "pulses on").count(),
                1
            );
        }
        Attempt::ChangedGain => {
            assert_ne!(actual.applied, opened.applied);
            assert!(matches!(refused, PlanError::OtherSettings));
        }
        Attempt::BeforeOpen
        | Attempt::FailedStartCleanup
        | Attempt::StaleOpening
        | Attempt::StaleTerminal
        | Attempt::ProcessDeath { .. } => {
            unreachable!()
        }
        Attempt::Cancelled | Attempt::Unannounced => {
            assert_eq!(actual, opened);
            assert!(matches!(refused, PlanError::NotRecovering));
        }
    }
    let mut ended = cam_recorder_session::Ended {
        process: replacement.finish(),
    };
    let retired = session.retire(&mut ended, supervisor.settle());
    assert_eq!(retired.is_err(), matches!(attempt, Attempt::Unannounced));
    let report = session.finish_retired();
    assert_eq!(
        report.outcome.problem.is_none(),
        matches!(attempt, Attempt::Cancelled)
    );
    assert!(log.close(PATIENCE).failure.is_none());
}
