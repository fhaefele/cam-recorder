//! A session with real images and files, in which the test decides when everything happens.

use std::{
    cell::Cell,
    collections::{HashMap, VecDeque},
    fs,
    num::NonZeroUsize,
    panic,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, SystemTime},
};

use cam_recorder_camera_protocol::{BoardFacts, CameraFacts, OpenRequest, Opened};
use cam_recorder_camera_supervisor::LaunchId;
use cam_recorder_config::{CameraReadback, DeclaredSession, Readback, RequestedSession};
use cam_recorder_events::{
    AcknowledgementOutput, AcknowledgementRoute, Capacity, Decision, Event, EventBody, FrontGpio,
    HardwareConfiguration, HostNanos, Machine, RejectionReason, RouteDetails, SessionLog,
    SessionStart, Startup, Validity, WriterFailure,
};
use cam_recorder_images::{ImagePool, Usage};
use cam_recorder_model::{CameraName, RunId};
use cam_recorder_output::RunDirectory;
use cam_recorder_recording::{Recording, Samples};
use cam_recorder_requests::{
    Input, MonotonicNanos, RecordingRequest, RequestSource, StopCause, StopRequest,
};
use cam_recorder_run_report::RunReport;
use cam_recorder_writer::{Publication, Written};

use super::camera::{Cameras, MS, PERIOD, Trouble, picture, transfer_time, waited};
use crate::{
    Admission, Limits, Outcome, Plan, RestartPurpose, Revision,
    core::{Closed, Core, Effect},
    files::{FilesAnswer, FilesOrder, follow as follow_files},
    run::Inputs,
    writers::{Followed, WriteJob, WriterAnswer, WriterOrder, follow, work, write},
};

/// How the disk treats one recording or file name.
#[derive(Clone, Copy, Debug)]
pub struct DiskTurn {
    /// Until an order is followed, and from then until the session knows.
    pub before_ms: u64,
    pub after_ms: u64,
    /// If it is a recording.
    pub fate: Fate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fate {
    Written,
    /// The disk is full.
    Fails,
    /// The thread has a mistake and panics once the file is written.
    Panics,
    /// The final name is visible but the disk cannot confirm it.
    SyncFails,
}

impl DiskTurn {
    pub const PROMPT: Self = Self {
        before_ms: 1,
        after_ms: 1,
        fate: Fate::Written,
    };
}

#[derive(Clone, Copy, Debug)]
pub enum Command {
    Unlock,
    Lock,
    Replace(RestartPurpose),
    RefuseCommit,
    ExpectDraining,
    ExpectUnlocked,
    ExpectWaitingForInput(bool),
    /// Hand off a running session before the next trigger decision.
    ControlTurn,
}

#[derive(Default)]
struct Controller {
    revision: u32,
    since: Option<HostNanos>,
    refuse: Arc<AtomicBool>,
    waiting_for_input: Arc<AtomicBool>,
}

impl Admission for Controller {
    fn started(&mut self, purpose: RestartPurpose, number: u32) -> bool {
        if self.refuse.load(Ordering::Relaxed) {
            return false;
        }
        match purpose {
            RestartPurpose::Apply => assert!(number > self.revision),
            RestartPurpose::Restore | RestartPurpose::Preview(_) => {
                assert_eq!(number, self.revision)
            }
            RestartPurpose::Lock => panic!("a Lock is not an installation"),
        }
        self.revision = number;
        self.since = None;
        true
    }

    fn waiting_for_input(&mut self) {
        assert!(!self.waiting_for_input.swap(true, Ordering::Relaxed));
    }

    fn ready(&mut self, now: HostNanos) -> bool {
        self.waiting_for_input.store(false, Ordering::Relaxed);
        self.since = Some(now);
        true
    }

    fn may_record(&self, detected: HostNanos) -> Result<u32, RejectionReason> {
        if self.refuse.load(Ordering::Relaxed) {
            return Err(RejectionReason::Tuning);
        }
        if self.since.is_none_or(|since| detected <= since) {
            return Err(RejectionReason::NotArmed);
        }
        Ok(self.revision)
    }
}

/// Everything that happens in a session. Times count from its start.
#[derive(Clone, Debug)]
pub struct Story {
    pub cameras: usize,
    pub capacity: u64,
    pub pre: u64,
    pub post: u64,
    /// How long the output stays high.
    pub acknowledgement_ms: u64,
    pub report_every_us: u64,
    /// Whether a request can also come from the front input, which stays low.
    pub front: bool,
    pub auto_recovery: bool,
    pub requests_ms: Vec<u64>,
    pub tuning: Vec<(u64, Command)>,
    /// How long each request takes until it is complete, as a key that sends several bytes.
    pub keys_ms: Vec<u64>,
    pub stop_ms: u64,
    pub troubles: Vec<Trouble>,
    pub replacements: Vec<Vec<Trouble>>,
    /// Pause before the first session turn with each replacement.
    pub restart_pauses_ms: Vec<u64>,
    pub retries: usize,
    /// How long the recorder does other things before it looks at the messages again.
    /// So long the session needs between the last message and its decisions.
    pub late_us: u64,
    /// Messages come all the time, so that the session finds none left only so often.
    pub busy_ms: u64,
    pub boundary_timeout_ms: u64,
    pub pauses_us: Vec<u64>,
    pub disk: Vec<DiskTurn>,
    /// From then on the disk answers nothing until the session is over.
    pub disk_hangs_ms: Option<u64>,
    pub log_fails_ms: Option<u64>,
    /// Then a fault speaks against every recording of the current acquisition.
    pub accused_ms: Option<u64>,
}

impl Default for Story {
    /// Two cameras, and nothing goes wrong. A second of pulses.
    fn default() -> Self {
        Self {
            cameras: 2,
            capacity: 2,
            pre: 3,
            post: 6,
            acknowledgement_ms: 8,
            report_every_us: 200_000,
            front: false,
            auto_recovery: true,
            requests_ms: vec![],
            tuning: vec![],
            keys_ms: vec![0],
            stop_ms: 1000,
            troubles: vec![],
            replacements: vec![],
            restart_pauses_ms: vec![],
            retries: 0,
            late_us: 0,
            busy_ms: 0,
            boundary_timeout_ms: 1000,
            pauses_us: vec![700],
            disk: vec![DiskTurn::PROMPT],
            disk_hangs_ms: None,
            log_fails_ms: None,
            accused_ms: None,
        }
    }
}

impl Story {
    fn toml(&self, takes: &Path) -> String {
        let mut text = format!(
            "schema_version = 2\n\
             [hardware]\nboard_serial = \"SYN-BOARD\"\nframe_rate_hz = 200\npulse_width_us = 10\n\
             [camera]\npixel_format = \"Mono8\"\nexposure_time_us = 1500\ngain_db = 0\n\
             [recording]\ndirectory = \"{}\"\nfilename = \"take\"\n\
             pre_trigger_frames = {}\npost_trigger_frames = {}\nrecording_capacity = {}\n\
             acknowledgement_pulse_ms = {}\nfront_gpio_enabled = {}\n\
             boundary_timeout_ms = {}\nauto_recovery = {}\n",
            takes.display(),
            self.pre,
            self.post,
            self.capacity,
            self.acknowledgement_ms,
            self.front,
            self.boundary_timeout_ms,
            self.auto_recovery,
        );
        for (index, camera) in CameraName::ALL.into_iter().take(self.cameras).enumerate() {
            text += &format!("[{camera}]\nhardware_id = \"SYN-{index}\"\nroi = [16, 4, 16, 4]\n");
        }
        text
    }
}

enum DiskWork {
    Files(FilesOrder),
    Write(Box<WriteJob>, Fate),
    Order(u64, WriterOrder, Fate),
}

enum DiskAnswer {
    Files(FilesAnswer),
    Writer(u64, WriterAnswer),
}

/// An accepted recording as the bench saw it.
#[derive(Clone, Debug)]
pub struct Accepted {
    pub acquisition: u64,
    first_pulse: u64,
    pub path: String,
    /// The pulse of the newest image that the session had when it accepted this.
    pub boundary: u64,
    /// Another complete group was still waiting for a copy at commit.
    pub group_waiting: bool,
}

/// A session that is over.
pub struct Done {
    pub outcome: Outcome,
    pub events: Vec<Event>,
    pub accepted: Vec<Accepted>,
    pub report: RunReport,
    pub usage: Usage,
    /// Whether a fault spoke against all recordings of the current acquisition.
    pub was_accused: bool,
    /// The camera process has ended by itself.
    pub has_died: bool,
    /// The first pulse of the last start.
    pub first_pulse: Option<u64>,
    pub starts: u64,
    /// The disk did what it still had to do only after the session was over.
    pub had_late_work: bool,
    pub names_released: usize,
    _root: tempfile::TempDir,
}

/// Images of each camera before and after the boundary.
struct Window {
    pre: u64,
    post: u64,
}

struct Bench {
    now: u64,
    core: Core,
    cameras: Cameras,
    run: RunDirectory,
    work: VecDeque<(u64, u64, DiskWork)>,
    answers: Vec<(u64, DiskAnswer)>,
    written: HashMap<u64, Written>,
    turns: Vec<DiskTurn>,
    next_turn: usize,
    names_released: usize,
    refuse: Arc<AtomicBool>,
    waiting_for_input: Arc<AtomicBool>,
    hangs_from: u64,
    log: SessionLog,
    events: Vec<Event>,
    accepted: Vec<Accepted>,
    groups_taken: usize,
    /// Which group was the boundary of the last accepted request.
    last_boundary: Option<usize>,
    window: Window,
    /// Whether a request at every enabled input would be noticed.
    watches_inputs: bool,
    was_accused: bool,
}

const START: u64 = 5_000_000 * MS;
/// How long the session waits for a missing reading.
pub const LIMIT_MS: u64 = 800;
pub const WRITER_WAIT_MS: u64 = 2_000;

/// What was asked for, and what the cameras have reported.
pub fn settings(story: &Story, takes: &Path) -> (RequestedSession, Readback) {
    let declared = DeclaredSession::parse(story.toml(takes).as_bytes()).unwrap();
    let requested = declared.with_directory(takes).unwrap();
    let settings = requested.settings();
    let cameras = settings.cameras.values().map(|camera| {
        let readback = CameraReadback {
            pixel_format: settings.pixel_format,
            settings: camera.settings.clone(),
        };
        (camera.hardware_id.clone(), readback)
    });
    let readback = Readback {
        frame_rate_hz: 200.0,
        pulse_width_us: 10.0,
        cameras: cameras.collect(),
    };
    (requested, readback)
}

pub fn play(story: &Story) -> Done {
    play_with_inputs(story, false)
}

pub fn play_with_inputs(story: &Story, with_signals: bool) -> Done {
    let (bench, root) = captured(story, !story.replacements.is_empty(), with_signals);
    let directory = bench.run.path().to_owned();
    bench.finish(directory, root)
}

pub(crate) fn preview_for_control_turn() -> (Core, RunDirectory, SessionLog, tempfile::TempDir) {
    let (bench, root) = change::preview();
    (bench.core, bench.run, bench.log, root)
}

pub(crate) fn for_control_turn() -> (Core, RunDirectory, SessionLog, tempfile::TempDir) {
    let (bench, root) = captured(
        &Story {
            tuning: vec![(350, Command::ControlTurn)],
            ..Story::default()
        },
        true,
        true,
    );
    (bench.core, bench.run, bench.log, root)
}

fn captured(story: &Story, managed: bool, with_signals: bool) -> (Bench, tempfile::TempDir) {
    let root = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(root.path()).unwrap();
    let takes = base.join("takes");
    let (requested, readback) = settings(story, &takes);
    let names: Vec<_> = requested.settings().cameras.keys().copied().collect();
    let applied = requested.applied(&readback).unwrap();
    let request = OpenRequest::from(requested.settings());
    let layout = request.slot_layout(&readback).unwrap();
    // Far more than a session needs, so a group never waits for a slot.
    let slots = u32::try_from(story.capacity * (story.pre + story.post) + 400).unwrap();
    let pool = ImagePool::allocate(layout, slots.try_into().unwrap(), 1 << 30).unwrap();

    let mut run = RunDirectory::create(&takes, SystemTime::now()).unwrap();
    let directory = run.path().to_owned();
    let log = SessionLog::start(run.create_log().unwrap()).unwrap();
    let saved = run.save_settings(0, applied.effective_toml()).unwrap();
    let run_id = RunId::from_bytes([9; 16]);
    let begin = opening_events(story, &requested, &applied, &directory, &saved.path, run_id);
    let EventBody::AcknowledgementStartup(route) = begin.last().unwrap().clone() else {
        unreachable!();
    };
    let plan = Plan {
        revision: Revision::new(0, requested.clone(), applied).unwrap(),
        run_id,
        opened: opened(&names, readback),
        route,
        writer_threads: NonZeroUsize::MIN,
        limits: Limits {
            counters: Duration::from_millis(LIMIT_MS),
            writers: Duration::from_millis(WRITER_WAIT_MS),
            ..Limits::default()
        },
    };
    let mut bench = Bench {
        now: START,
        core: Core::new(
            plan.clone(),
            pool.bytes(),
            std::process::id(),
            HostNanos(START),
        )
        .unwrap(),
        cameras: Cameras::new(
            1,
            names,
            pool,
            story.troubles.clone(),
            story.report_every_us * 1000,
        ),
        run,
        work: VecDeque::new(),
        answers: Vec::new(),
        written: HashMap::new(),
        turns: story.disk.clone(),
        next_turn: 0,
        names_released: 0,
        refuse: Arc::default(),
        waiting_for_input: Arc::default(),
        hangs_from: story.disk_hangs_ms.map_or(u64::MAX, |ms| START + ms * MS),
        log,
        events: Vec::new(),
        accepted: Vec::new(),
        groups_taken: 0,
        last_boundary: None,
        window: Window {
            pre: story.pre,
            post: story.post,
        },
        watches_inputs: !story.front,
        was_accused: false,
    };
    bench.core.managed = managed;
    if !story.tuning.is_empty() {
        bench
            .core
            .set_admission(Controller {
                revision: 0,
                since: None,
                refuse: Arc::clone(&bench.refuse),
                waiting_for_input: Arc::clone(&bench.waiting_for_input),
            })
            .unwrap();
    }
    for body in &begin {
        bench.core.announce(body.clone(), HostNanos(START));
    }
    bench.core.caught_up(HostNanos(START), true);
    bench.perform(true);
    (bench.capture(story, &plan, &begin, with_signals), root)
}

impl Bench {
    fn capture(
        mut self,
        story: &Story,
        plan: &Plan,
        begin: &[EventBody],
        with_signals: bool,
    ) -> Self {
        let mut replacements = story.replacements.iter();
        let mut tuning = VecDeque::from(story.tuning.clone());
        let mut restart_pauses = story.restart_pauses_ms.iter();
        let (sender, queue) = mpsc::channel();
        let stopping = Cell::new(false);
        let stopped = || stopping.get();
        let mut controls = Inputs::new(&queue, if with_signals { Some(&stopped) } else { None });
        let requests = story.requests_ms.iter().zip(story.keys_ms.iter().cycle());
        let requests = requests.map(|(&ms, key)| (ms + key, ms, None));
        let mut inputs: Vec<_> = requests.collect();
        // A session that does not end by itself is stopped at last.
        inputs.push((story.stop_ms, story.stop_ms, Some(StopCause::CtrlC)));
        inputs.sort_by_key(|(complete, ..)| *complete);
        let mut inputs = VecDeque::from(inputs);
        let mut log_fails = story.log_fails_ms.map(|ms| START + ms * MS);
        let mut accused = story.accused_ms.map(|ms| START + ms * MS);
        let mut pauses = story.pauses_us.iter().cycle();
        let mut caught_up = 0;
        while !self.core.can_close_cameras() {
            assert!(self.now < START + 60_000 * MS, "the session does not end");
            self.now += pauses.next().unwrap() * 1000;
            self.now = self.cameras.back(self.now).unwrap_or(self.now);
            self.cameras.advance(self.now);
            while let Some(event) = self.cameras.next(self.now) {
                let is_group = matches!(event, cam_recorder_camera_supervisor::Event::Group(_));
                self.groups_taken += usize::from(is_group);
                self.watches_inputs |=
                    matches!(event, cam_recorder_camera_supervisor::Event::Input(_));
                self.core.camera(event, HostNanos(self.now));
                self.perform(true);
                // The disk answers at any moment, also between two messages.
                self.disk_works(false);
                self.perform(true);
            }
            let idle = !self.cameras.is_dead && self.now >= caught_up + story.busy_ms * MS;
            if self.cameras.is_dead {
                self.core
                    .camera_failed("synthetic end", true, HostNanos(self.now));
                assert!(!self.core.is_deciding(), "lost process left a live ticket");
            } else if idle {
                caught_up = self.now;
                self.now += story.late_us * 1000;
            }
            self.perform(true);
            while let Some((_, ms, cause)) =
                inputs.pop_front_if(|(complete, ..)| START + *complete * MS <= self.now)
            {
                let detected = MonotonicNanos(START + ms * MS);
                let input = match cause {
                    Some(cause) => {
                        stopping.set(true);
                        Input::Stop(StopRequest { cause, detected })
                    }
                    None => Input::Request(RecordingRequest {
                        source: RequestSource::Keyboard,
                        detected,
                    }),
                };
                sender.send(input).unwrap();
            }
            while let Some((_, command)) =
                tuning.pop_front_if(|(at, _)| START + *at * MS <= self.now)
            {
                let now = HostNanos(self.now);
                match command {
                    Command::Unlock => self.core.begin_tuning(now),
                    Command::Lock => {
                        assert!(self.core.retire_for_tuning(
                            RestartPurpose::Lock,
                            "test-lock".into(),
                            now
                        ))
                    }
                    Command::Replace(purpose) => {
                        assert!(
                            self.core
                                .retire_for_tuning(purpose, "test-replace".into(), now)
                        )
                    }
                    Command::RefuseCommit => {
                        assert!(self.core.is_deciding());
                        self.refuse.store(true, Ordering::Relaxed);
                    }
                    Command::ExpectDraining => assert!(!self.core.tuning_drained()),
                    Command::ExpectUnlocked => assert!(self.core.tuning_drained()),
                    Command::ExpectWaitingForInput(expected) => {
                        assert_eq!(self.waiting_for_input.load(Ordering::Relaxed), expected);
                    }
                    Command::ControlTurn => return self,
                }
            }
            controls.take(&mut self.core, idle, || HostNanos(self.now));
            self.perform(true);
            if log_fails.take_if(|at| *at <= self.now).is_some() {
                self.core.log_failed("synthetic", HostNanos(self.now));
            }
            if accused.take_if(|at| *at <= self.now).is_some() {
                self.was_accused = true;
                self.core.accuse_everything(HostNanos(self.now));
                self.perform(true);
            }
            self.disk_works(false);
            self.perform(true);
            if self.core.can_close_cameras()
                && self.core.disposition == crate::Disposition::Recovering
                && let Some(troubles) = replacements.next()
            {
                let now = HostNanos(self.now);
                self.core.cameras_closed(
                    Closed {
                        frame_triggers_stopped: Some(true),
                        acknowledgement: AcknowledgementOutput::Low,
                    },
                    now,
                );
                self.perform(false);
                assert_eq!(self.core.disposition, crate::Disposition::Recovering);
                for _ in 0..story.retries {
                    self.core.opening().unwrap();
                    self.core
                        .opening_closed(self.core.closed.clone().unwrap(), now);
                    self.core.retry("camera missing".into(), now);
                    self.core.service(now);
                    self.perform(false);
                }
                self.core.opening().unwrap();
                let request = OpenRequest::from(plan.revision.settings());
                self.core
                    .restart(
                        &plan.opened,
                        std::process::id(),
                        Some(&request),
                        &plan.route,
                        None,
                        now,
                    )
                    .unwrap();
                let names = plan.opened.cameras.keys().copied().collect();
                let pool = self.cameras.pool;
                pool.reclaim_granted();
                self.cameras = Cameras::new(
                    self.cameras.acquisition + 1,
                    names,
                    pool,
                    troubles.clone(),
                    story.report_every_us * 1000,
                );
                self.last_boundary = None;
                self.groups_taken = 0;
                self.watches_inputs = !story.front;
                for mut body in begin.iter().skip(1).cloned() {
                    if let EventBody::Startup(startup) = &mut body {
                        startup.capacity = self.core.capacity();
                    }
                    self.core.announce(body, now);
                }
                self.now += restart_pauses.next().copied().unwrap_or(0) * MS;
                controls.take(&mut self.core, true, || HostNanos(self.now));
                self.perform(true);
            }
        }
        self
    }

    fn finish(mut self, directory: PathBuf, root: tempfile::TempDir) -> Done {
        let is_known = !self.cameras.is_dead;
        let closed = Closed {
            frame_triggers_stopped: is_known.then_some(true),
            acknowledgement: if is_known {
                AcknowledgementOutput::Low
            } else {
                AcknowledgementOutput::Unknown
            },
        };
        self.core.cameras_closed(closed, HostNanos(self.now));
        self.perform(false);
        for _ in 0..20_000 {
            if self.core.is_drained() || self.core.writer_time_left(HostNanos(self.now)).is_none() {
                break;
            }
            self.now += MS;
            self.disk_works(false);
            self.core.service(HostNanos(self.now));
            self.perform(false);
        }
        let had_late_work = !self.core.is_drained();
        self.core.finish(HostNanos(self.now), false);
        self.perform(false);
        // The threads of the disk wake up when nobody listens any more.
        self.disk_works(true);
        let closed = self.log.close(Duration::from_secs(20));
        assert!(closed.failure.is_none(), "{:?}", closed.failure);
        let outcome = self.core.outcome();
        drop((self.work, self.answers, self.written));
        Done {
            outcome,
            events: self.events,
            accepted: self.accepted,
            report: RunReport::new(&directory),
            was_accused: self.was_accused,
            has_died: self.cameras.is_dead,
            first_pulse: self.cameras.origin,
            starts: self.cameras.starts,
            usage: self.cameras.pool.usage(),
            had_late_work,
            names_released: self.names_released,
            _root: root,
        }
    }

    fn perform(&mut self, are_open: bool) {
        while let Some(effect) = self.core.next_effect() {
            let turn = self.turns[self.next_turn % self.turns.len()];
            let due = self.now + turn.before_ms * MS;
            let answered = turn.after_ms * MS;
            match effect {
                Effect::Log(event, file) => {
                    match &event.body {
                        EventBody::WriterComplete(report) => {
                            let file = file.expect("missing publication identity");
                            assert_eq!(file.path, Path::new(&report.path));
                        }
                        _ => assert!(file.is_none(), "identity without a completed publication"),
                    }
                    self.log_event(*event);
                }
                Effect::Cameras(order) => {
                    let result = if are_open {
                        self.cameras.order(order, self.now)
                    } else {
                        Err("closed".to_owned())
                    };
                    if let Err(reason) = result {
                        self.core.order_refused(order, reason, HostNanos(self.now));
                    }
                }
                Effect::Files(order) => {
                    self.names_released += usize::from(matches!(order, FilesOrder::Release(_)));
                    self.next_turn += 1;
                    self.work.push_back((due, answered, DiskWork::Files(order)));
                }
                Effect::Write(job) => {
                    self.next_turn += 1;
                    let work = DiskWork::Write(job, turn.fate);
                    self.work.push_back((due, answered, work));
                }
                Effect::Writer(number, order) => {
                    self.next_turn += 1;
                    let work = DiskWork::Order(number, order, turn.fate);
                    self.work.push_back((due, answered, work));
                }
                Effect::WriterDone(number) => {
                    assert!(!self.written.contains_key(&number), "it still has a file");
                }
            }
        }
    }

    fn log_event(&mut self, event: Event) {
        if let EventBody::TuningRestarting(restart) = &event.body {
            self.last_boundary = None;
            self.cameras.acquisition = restart.next_acquisition_index.get();
        }
        if let EventBody::TriggerEligibility(event) = &event.body {
            assert!(!event.eligible || self.watches_inputs, "nobody looks there");
        }
        if let EventBody::Request(request) = &event.body
            && let Decision::Accepted { segment, .. } = &request.decision
        {
            let is_newest = !self.cameras.has_message(self.now);
            assert!(
                is_newest,
                "an image had arrived that is not before the boundary"
            );
            let detected = request.detected_ns.0;
            let later = &self.cameras.groups[self.groups_taken..];
            assert!(
                !self.cameras.keeps_group_from(detected)
                    && later.iter().all(|(_, received)| *received > detected),
                "an image from before the request comes after the boundary"
            );
            // The history begins again after each window, and has to be complete before the
            // request begins.
            let first = match self.last_boundary.filter(|_| self.window.pre > 0) {
                Some(boundary) => boundary + 1 + self.window.post as usize,
                None => {
                    let rate = cam_recorder_timing::FrameRate::from_hz(200.0).unwrap();
                    self.cameras.first_group
                        + cam_recorder_timing::PulseRun::settling_groups(rate) as usize
                }
            };
            let (_, is_full) = self.cameras.groups[first + self.window.pre as usize - 1];
            assert!(
                is_full <= detected,
                "the request began while the history was collected"
            );
            self.last_boundary = Some(self.groups_taken - 1);
            assert_eq!(
                segment.capture_acquisition_index.get(),
                self.cameras.acquisition
            );
            self.accepted.push(Accepted {
                acquisition: self.cameras.acquisition,
                first_pulse: self.cameras.origin.unwrap(),
                path: segment.event_id.as_str().to_owned(),
                // Camera zero may already have skipped a pulse without detection.
                boundary: (self.groups_taken - self.cameras.first_group) as u64,
                group_waiting: self.cameras.keeps_group_from(event.monotonic_ns.0),
            });
        }
        let _ = self.log.append(&event);
        self.events.push(event);
    }

    /// Follows the orders whose time has come. `is_over` if nobody waits for answers.
    fn disk_works(&mut self, is_over: bool) {
        if self.now >= self.hangs_from && !is_over {
            return;
        }
        let is_due = |due: u64| due <= self.now || is_over;
        let (ready, waiting) = std::mem::take(&mut self.work)
            .into_iter()
            .partition(|(due, ..)| is_due(*due));
        self.work = waiting;
        let ready: VecDeque<_> = ready;
        for (_, answered, work) in ready {
            let answer = match work {
                DiskWork::Files(order) => follow_files(&mut self.run, order).map(DiskAnswer::Files),
                DiskWork::Write(job, fate) => Some(self.write(*job, fate)),
                DiskWork::Order(number, order, fate) => {
                    let written = self.written.remove(&number).expect("nothing is written");
                    let answer = match follow(written, order) {
                        Ok(Followed::Stored(written)) => {
                            self.written.insert(number, *written);
                            WriterAnswer::Stored
                        }
                        Ok(Followed::Finished(publication, file)) => {
                            assert!(!is_over, "published after the end of the session");
                            if self.was_accused
                                && let Publication::Complete(event) = &publication
                                && event.segment.capture_acquisition_index.get()
                                    == self.cameras.acquisition
                            {
                                assert_ne!(
                                    event.validity,
                                    Validity::Valid,
                                    "published after a fault"
                                );
                            }
                            let publication = match (publication, fate) {
                                (Publication::Complete(event), Fate::SyncFails) => {
                                    let failure = WriterFailure {
                                        segment: event.segment,
                                        error: "the directory could not be synced".into(),
                                    };
                                    Publication::Failed(
                                        failure,
                                        cam_recorder_output::Published::Yes,
                                    )
                                }
                                (publication, _) => publication,
                            };
                            WriterAnswer::Finished(publication, file)
                        }
                        Err(failure) => WriterAnswer::Failed(failure),
                    };
                    Some(DiskAnswer::Writer(number, answer))
                }
            };
            self.answers
                .extend(answer.map(|answer| (self.now + answered, answer)));
        }
        if is_over {
            return;
        }
        let (ready, waiting) = std::mem::take(&mut self.answers)
            .into_iter()
            .partition(|(due, _)| *due <= self.now);
        self.answers = waiting;
        let ready: Vec<_> = ready;
        for (_, answer) in ready {
            match answer {
                DiskAnswer::Files(answer) => self.core.files(answer, HostNanos(self.now)),
                DiskAnswer::Writer(number, answer) => {
                    self.core.writer(number, answer, HostNanos(self.now));
                }
            }
        }
    }

    fn write(&mut self, job: WriteJob, fate: Fate) -> DiskAnswer {
        for (index, camera) in job.segment.cameras().iter().enumerate() {
            for frame in camera.frames.iter().flatten() {
                let mut row = vec![0; frame.image.image.shape().row_bytes()];
                frame.image.image.image().copy_rows(0..1, &mut row);
                let pulse = row[1..9].try_into().unwrap();
                let expected = waited(index, u64::from_le_bytes(pulse)).as_nanos();
                assert_eq!(u128::from(frame.image.acquisition_latency_ns), expected);
            }
        }
        let (number, segment) = (job.number, job.segment.identity.clone());
        let result = match fate {
            Fate::Written | Fate::SyncFails => write(job),
            Fate::Fails => {
                let error = "the synthetic disk is full".into();
                Err(WriterFailure { segment, error })
            }
            Fate::Panics => {
                let last = Cell::new(None);
                let (_orders, received) = mpsc::channel();
                work(
                    job,
                    MonotonicNanos::now(),
                    &received,
                    &|answer| match answer {
                        WriterAnswer::Stored => {
                            panic::resume_unwind(Box::new("a synthetic mistake"))
                        }
                        answer => last.set(Some(answer)),
                    },
                );
                return DiskAnswer::Writer(number, last.take().unwrap());
            }
        };
        let answer = match result {
            Ok(written) => {
                self.written.insert(number, written);
                WriterAnswer::Stored
            }
            Err(failure) => WriterAnswer::Failed(failure),
        };
        DiskAnswer::Writer(number, answer)
    }
}

/// The pulses of the images of each camera. Every image has to be exactly what its camera made.
pub fn pulses(path: &Path, accepted: &Accepted) -> (Option<bool>, Vec<Vec<u64>>) {
    let recording = Recording::open(path).unwrap();
    let cameras = recording.contents().cameras.iter().enumerate();
    let pulses = cameras.map(|(index, camera)| {
        let name: CameraName = camera.name.parse().unwrap();
        let frames = recording
            .observed_frames(index, cam_recorder_timing::TRANSFER_CLOCK)
            .unwrap();
        let images = frames.into_iter().filter_map(|frame| {
            let image = frame.image?;
            let Samples::Eight(bytes) = recording.read_image(index, image).unwrap() else {
                panic!("another format");
            };
            let pulse = u64::from_le_bytes(bytes[1..9].try_into().unwrap());
            assert_eq!(
                bytes,
                picture(accepted.acquisition, name, pulse, bytes.len()),
                "{}",
                path.display()
            );
            let expected = transfer_time(accepted.first_pulse, index, pulse);
            assert_eq!(
                frame.device_timestamp_ns,
                Some(expected),
                "{}",
                path.display()
            );
            Some(pulse)
        });
        images.collect()
    });
    let pulses = pulses.collect();
    (recording.contents().valid(), pulses)
}

impl Done {
    pub fn log(&self) -> String {
        let lines: Vec<_> = self.events.iter().map(Event::to_json).collect();
        lines.join("\n")
    }

    pub fn count(&self, name: &str) -> usize {
        let named = self.events.iter().filter(|event| event.body.name() == name);
        named.count()
    }

    /// When the images of a pulse are there, from the first pulse on.
    pub fn received(pulse: u64) -> u64 {
        pulse * PERIOD - PERIOD + 3 * MS
    }
}

pub fn opened(names: &[CameraName], applied: Readback) -> Opened {
    let text = || "synthetic".to_owned();
    let facts = |channel| CameraFacts {
        serial: format!("SYN-{channel}"),
        model: text(),
        connector: channel + 1,
        channel,
        driver_buffers: 16,
        sensor_readout_us: 1000.0,
        highest_acquisition_rate_hz: 390.0,
        highest_transfer_rate_hz: 2000.0,
        link: Ok("CXP12_X1".into()),
    };
    Opened {
        board_hz: None,
        board: BoardFacts {
            serial: text(),
            model: text(),
            applet: text(),
            sdk_version: text(),
        },
        applied,
        cameras: names.iter().copied().zip((0..).map(facts)).collect(),
        generator: names[0],
        warnings: vec![],
    }
}

fn opening_events(
    story: &Story,
    requested: &cam_recorder_config::RequestedSession,
    applied: &cam_recorder_config::AppliedSession,
    directory: &Path,
    settings: &Path,
    run_id: RunId,
) -> Vec<EventBody> {
    let text = |path: &Path| path.to_str().unwrap().to_owned();
    let json = |text: &str| serde_json::from_str(text).unwrap();
    vec![
        EventBody::SessionStart(SessionStart {
            configuration_path: "/etc/synthetic.toml".into(),
            run_directory: text(directory),
        }),
        EventBody::Startup(Box::new(Startup {
            writer_helpers_per_worker: None,
            configuration_path: "/etc/synthetic.toml".into(),
            run_directory: text(directory),
            run_id: run_id.to_string(),
            filename_template: "take".into(),
            configuration_sha256: applied.sha256().into(),
            effective_configuration_path: text(settings),
            camera_count: story.cameras as u64,
            capacity: Capacity {
                recording_capacity: story.capacity.try_into().unwrap(),
                outstanding_segments: 0,
            },
            frame_rate_hz: Some(200.0),
            pre_trigger_frames: story.pre,
            post_trigger_frames: story.post,
            keyboard_binding: Some("Ctrl+R".into()),
            front_gpio_enabled: story.front,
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
            camera_ids: (0..story.cameras)
                .map(|index| format!("SYN-{index}"))
                .collect(),
            ports: Default::default(),
            grab_strategy: "every-image".into(),
            cameras: Default::default(),
        }),
        EventBody::AcknowledgementStartup(AcknowledgementRoute {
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
        }),
    ]
}

fn safely_ended(pool: Option<ImagePool>) -> crate::Ended {
    use cam_recorder_camera_protocol::{ExitReason, ReleaseReport};
    use cam_recorder_camera_supervisor::{End, Exit, Outputs};

    crate::Ended {
        process: End {
            launch: LaunchId::default(),
            failure: None,
            exit: Exit::Reason(ExitReason::Finished),
            outputs: if pool.is_some() {
                Outputs::Safe
            } else {
                Outputs::Untouched
            },
            release: pool.as_ref().map(|_| ReleaseReport {
                triggers_stopped: Ok(()),
                acknowledgement_low: Ok(()),
                released: Ok(()),
            }),
            events: vec![],
            pool,
            output: Default::default(),
        },
    }
}

fn assert_shutdown(log: SessionLog, report: crate::Report, output: AcknowledgementOutput) {
    assert!(log.close(Duration::from_secs(20)).failure.is_none());
    let log = fs::read_to_string(report.run.unwrap().path().join("runtime.jsonl")).unwrap();
    let mut reader = cam_recorder_events::LogReader::new(log.as_bytes());
    let events: Vec<_> = reader
        .by_ref()
        .map(|line| line.content.unwrap().into_event().unwrap().body)
        .collect();
    assert_eq!(
        events
            .iter()
            .filter(|body| matches!(body, EventBody::AcquisitionStopped(_)))
            .count(),
        1
    );
    let Some(EventBody::ShutdownComplete(end)) = events.last() else {
        unreachable!()
    };
    assert_eq!(end.stopped.acknowledgement_output, output);
    assert_eq!(
        end.stopped.frame_triggers_stopped,
        (output == AcknowledgementOutput::Low).then_some(true)
    );
    assert_eq!(reader.conflict(), None);
}

#[test]
fn writer_counts_one_rewrite_after_withdrawal_and_excludes_it_from_waiting() {
    // Keep the full window queued until the counters allow publication.
    let (mut bench, _root) = captured(
        &Story {
            requests_ms: vec![400],
            report_every_us: 100_000,
            disk_hangs_ms: Some(420),
            tuning: vec![(650, Command::ControlTurn)],
            ..Story::default()
        },
        true,
        false,
    );
    let Some((_, _, DiskWork::Write(job, _))) = bench.work.pop_front() else {
        panic!("no queued recording");
    };
    assert!(job.outcome.is_valid());
    let number = job.number;
    let now = HostNanos(bench.now);
    let queued = MonotonicNanos::now();
    let (event, finished, turns) = std::thread::scope(|scope| {
        let (send, orders) = mpsc::channel();
        let (answer, replies) = mpsc::channel();
        scope.spawn(move || {
            work(*job, queued, &orders, &|result| {
                answer.send((result, MonotonicNanos::now().0)).unwrap();
            });
        });
        let next = || replies.recv_timeout(Duration::from_secs(30)).unwrap();
        let mut turns = [(0, 0); 3];
        for (index, turn) in turns.iter_mut().enumerate() {
            let (answer, stored) = next();
            assert!(matches!(answer, WriterAnswer::Stored), "{answer:?}");
            bench.core.writer(number, answer, now);
            bench.perform(true);
            let Some((_, _, DiskWork::Order(id, order, _))) = bench.work.pop_front() else {
                panic!("no order after storage {index}");
            };
            assert_eq!(id, number);
            match (index, &order) {
                // Invalidate the recording before the worker takes permission.
                (0, WriterOrder::Publish(_)) => bench.core.accuse_everything(now),
                (1, WriterOrder::Rewrite(outcome)) => assert!(!outcome.is_valid()),
                (2, WriterOrder::Publish(_)) => {}
                _ => panic!("unexpected order {index}: {order:?}"),
            }
            *turn = (stored, MonotonicNanos::now().0);
            send.send(order).unwrap();
        }
        let (answer, finished) = next();
        let WriterAnswer::Finished(Publication::Complete(event), Some(_)) = answer else {
            panic!("publication failed: {answer:?}");
        };
        (event, finished, turns)
    });
    assert!(matches!(event.validity, Validity::Invalid { .. }));
    let timing = event.timing.unwrap();
    assert_eq!(timing.worker_started_ns.0, queued.0 + timing.queue_wait_ns);
    let stored = timing.worker_started_ns.0 + timing.initial_store_ns;
    let [
        (first_stored, _),
        (_, rewrite_sent),
        (rewritten, publish_sent),
    ] = turns;
    assert!(stored <= first_stored);
    assert_eq!(timing.store.compression_helpers, 1);
    assert_eq!(timing.store.verify_incomplete_helpers, 1);
    assert_eq!(timing.store.verify_complete_helpers, 1);
    let store = timing.store;
    let measured = store.image_stage_ns
        + store.verify_incomplete_ns
        + store.verify_complete_ns
        + store.sync_ns;
    assert!((1..=timing.initial_store_ns).contains(&measured));

    // The callbacks bracket each order on the same monotonic clock. Even a
    // stalled writer must account for the rewrite exactly once before naming.
    let rewrite = timing.rewrite_ns.unwrap();
    assert!((1..=rewritten - rewrite_sent).contains(&rewrite));
    let waited = turns
        .iter()
        .map(|(received, sent)| sent - received)
        .sum::<u64>();
    assert!(timing.publication_wait_ns >= waited);
    let publish = stored + timing.publication_wait_ns + rewrite;
    assert!(publish >= publish_sent);
    assert!(publish + timing.publication_ns <= finished);
    let active = timing.initial_store_ns + rewrite + timing.publication_ns;
    assert!(event.write_duration_seconds.as_nanos() <= u128::from(active));
    assert!(bench.log.close(Duration::from_secs(20)).failure.is_none());
}

#[test]
fn retire_returns_the_pool_before_a_writer_finishes_and_service_takes_a_stop() {
    use crate::{Disposition, Session};

    let (mut bench, _root) = captured(
        &Story {
            requests_ms: vec![300],
            disk_hangs_ms: Some(320),
            troubles: vec![Trouble::Lose {
                camera: 1,
                pulse: 120,
            }],
            ..Story::default()
        },
        true,
        false,
    );
    // Switch from simulated time to the host clock without expiring the writer.
    bench.core.plan.limits.writers = Duration::from_nanos(u64::MAX);
    let pool = bench.cameras.pool;
    let id = pool.id();
    let mut ended = safely_ended(Some(pool));
    let mut session = Session::with_core(
        bench.core,
        bench.run,
        ended.process.launch.clone(),
        Some(id),
        &bench.log,
    )
    .unwrap();
    let pool = session.retire(&mut ended, None).unwrap().unwrap();
    assert_eq!(pool.id(), id);
    assert!(pool.usage().retained > 0);
    let mut ended = safely_ended(None);
    session.opening_for(ended.process.launch.clone()).unwrap();
    assert!(session.retire(&mut ended, None).unwrap().is_none());
    session.retry("camera missing".into());
    assert_eq!(session.disposition(), Disposition::Recovering);
    let (sender, inputs) = mpsc::channel();
    sender
        .send(Input::Stop(StopRequest {
            cause: StopCause::CtrlC,
            detected: MonotonicNanos::now(),
        }))
        .unwrap();
    assert_eq!(session.service(&inputs), Disposition::Stopping);
    let report = session.finish_retired_until(|_, count| {
        assert_eq!(count, 1);
        true
    });
    assert_eq!(report.outcome.unfinished.len(), 1);
    assert!(
        report
            .outcome
            .problem
            .as_ref()
            .unwrap()
            .message
            .contains("operator")
    );
    assert_shutdown(bench.log, report, AcknowledgementOutput::Low);
}

#[test]
fn finishing_never_replays_a_retirement_or_infers_one_from_an_earlier_shutdown() {
    for retired in [false, true] {
        let (bench, _root) = captured(&Story::default(), true, false);
        let mut ended = safely_ended(Some(bench.cameras.pool));
        let mut session = crate::Session::with_core(
            bench.core,
            bench.run,
            ended.process.launch.clone(),
            None,
            &bench.log,
        )
        .unwrap();
        if retired {
            assert!(session.retire(&mut ended, None).unwrap().is_none());
            // Stale arguments to the old finish method must not replace the real shutdown.
            ended.process.outputs = cam_recorder_camera_supervisor::Outputs::Unknown;
        }
        let report = session.finish(&ended, None);
        assert_eq!(report.outcome.problem.is_none(), retired);
        let output = if retired {
            AcknowledgementOutput::Low
        } else {
            AcknowledgementOutput::Unknown
        };
        assert_shutdown(bench.log, report, output);
    }
}

#[test]
fn an_unretired_open_cannot_reuse_the_last_safe_outputs() {
    for duplicate in [false, true] {
        let (bench, _root) = captured(
            &Story {
                troubles: vec![Trouble::Lose {
                    camera: 1,
                    pulse: 120,
                }],
                ..Story::default()
            },
            true,
            false,
        );
        let pool = bench.cameras.pool;
        let id = pool.id();
        let mut ended = safely_ended(Some(pool));
        let mut session = crate::Session::with_core(
            bench.core,
            bench.run,
            ended.process.launch.clone(),
            Some(id),
            &bench.log,
        )
        .unwrap();
        let _pool = session.retire(&mut ended, None).unwrap().unwrap();
        session.opening_for(LaunchId::default()).unwrap();
        if duplicate {
            assert!(session.opening_for(LaunchId::default()).is_err());
        }
        let report = session.finish_retired();
        let problem = report.outcome.problem.as_ref().unwrap();
        assert_eq!(problem.kind, cam_recorder_events::ErrorType::Hardware);
        assert!(problem.message.contains("outputs"));
        assert_shutdown(bench.log, report, AcknowledgementOutput::Unknown);
    }
}

fn dies_while_high() -> Story {
    Story {
        acknowledgement_ms: 80,
        requests_ms: vec![300, 800],
        report_every_us: 20_000,
        troubles: vec![Trouble::Dies { ms: 350 }],
        ..Story::default()
    }
}

#[test]
fn the_player_gets_the_original_file_even_if_the_name_is_reused() {
    use cam_recorder_events::SegmentRef;
    use std::os::unix::fs::MetadataExt;

    #[derive(Default)]
    struct Player {
        expected: Option<SegmentRef>,
        received: usize,
    }

    impl crate::EventSink for &mut Player {
        fn append(&mut self, event: &Event) {
            if let EventBody::WriterComplete(report) = &event.body {
                // Simulate a replacement after publication and before playback.
                let path = Path::new(&report.path);
                fs::rename(path, path.with_extension("original")).unwrap();
                fs::write(path, b"unrelated file").unwrap();
                self.expected = Some(report.segment.clone());
            }
        }

        fn published(&mut self, path: &Path, metadata: &fs::Metadata, segment: &SegmentRef) {
            assert_eq!(self.expected.take().as_ref(), Some(segment));
            let original = fs::metadata(path.with_extension("original")).unwrap();
            assert_eq!(
                (metadata.dev(), metadata.ino()),
                (original.dev(), original.ino())
            );
            assert_ne!(metadata.ino(), fs::metadata(path).unwrap().ino());
            self.received += 1;
        }

        fn failure(&mut self) -> Option<String> {
            None
        }
    }

    // The failed acknowledgement postpones handover until camera closure.
    // The shorter recording is complete but invalid. The other is incomplete.
    for post in [1, 24] {
        let (mut bench, _root) = captured(
            &Story {
                post,
                ..dies_while_high()
            },
            false,
            false,
        );
        bench.core.plan.limits.writers = Duration::from_secs(20);
        let pool = bench.cameras.pool;
        pool.reclaim_granted();
        let id = pool.id();
        let ended = safely_ended(Some(pool));
        let mut player = Player::default();
        let session = crate::Session::with_core(
            bench.core,
            bench.run,
            ended.process.launch.clone(),
            Some(id),
            &mut player,
        )
        .unwrap();
        let summary = session.finish(&ended, None).outcome.summary;
        assert_eq!(summary.saved_invalid, u64::from(post == 1));
        assert_eq!(summary.incomplete, u64::from(post == 24));
        assert_eq!(player.received, usize::from(post == 1));
        assert!(player.expected.is_none());
        assert!(bench.log.close(Duration::from_secs(20)).failure.is_none());
    }
}

#[test]
fn cleanup_allows_a_new_acquisition_but_cannot_prove_the_interrupted_pulse() {
    use cam_recorder_events::AcknowledgementPhase;
    use cam_recorder_run_report::RequestState;

    for (post, expected) in [(1, RequestState::Invalid), (24, RequestState::Incomplete)] {
        let done = play(&Story {
            post,
            replacements: vec![vec![]],
            ..dies_while_high()
        });
        assert_eq!(done.outcome.problem, None, "{}", done.log());
        assert_eq!(done.count("recovery-complete"), 1);
        assert_eq!(done.usage.retained, 0);
        assert_eq!(done.report.count(expected), 1, "{}", done.report.text());
        assert_eq!(done.report.count(RequestState::Valid), 1);
        assert_eq!(done.accepted[1].acquisition, 2);

        let first = done
            .events
            .iter()
            .filter(|event| event.acquisition_index.get() == 1);
        let pulse: Vec<_> = first
            .filter_map(|event| match &event.body {
                EventBody::Acknowledgement(ack) => Some(ack),
                _ => None,
            })
            .collect();
        let [raised, failed, end] = pulse.as_slice() else {
            panic!("{}", done.log());
        };
        assert_eq!(raised.phase, AcknowledgementPhase::CommandIssued);
        assert!(raised.high_started_ns.0 > 0 && raised.failure.is_none());
        assert_eq!(failed.phase, AcknowledgementPhase::LowFailed);
        assert_eq!(end.phase, AcknowledgementPhase::Completed);
        assert!(end.repeated_failure);
        assert_eq!(end.failure, failed.failure);
        let reason = end.failure.as_deref().unwrap();
        assert!(reason.contains("before reporting low"));
        for event in [failed, end] {
            assert_eq!(event.high_completed_ns, raised.high_completed_ns);
            assert_eq!((event.low_started_ns, event.low_completed_ns), (None, None));
        }

        let mut path = PathBuf::from(&done.accepted[0].path);
        if expected == RequestState::Incomplete {
            path.set_extension("incomplete.h5");
        }
        let recording = Recording::open(&path).unwrap();
        let attributes = &recording.contents().trigger.as_ref().unwrap().attributes;
        assert_eq!(attributes.text("acknowledgement_failure"), Some(reason));
        assert_eq!(
            attributes.integer("acknowledgement_low_started_ns"),
            Some(0)
        );
        assert_eq!(
            attributes.integer("acknowledgement_low_completed_ns"),
            Some(0)
        );
    }
}

#[test]
fn explicit_acknowledgement_errors_end_a_managed_session() {
    for (trouble, message) in [
        (Trouble::RaiseFails, "cannot raise"),
        (Trouble::LowerFails, "cannot lower"),
    ] {
        let done = play(&Story {
            requests_ms: vec![300, 800],
            troubles: vec![trouble],
            replacements: vec![vec![]],
            ..Story::default()
        });
        assert_eq!(done.count("startup"), 1);
        assert_eq!(done.accepted.len(), 1);
        assert_eq!(done.outcome.summary.saved_valid, 0);
        let pulse = done
            .events
            .iter()
            .find_map(|event| match &event.body {
                EventBody::Acknowledgement(pulse)
                    if pulse.phase == cam_recorder_events::AcknowledgementPhase::Completed =>
                {
                    Some(pulse)
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(pulse.high_completed_ns.0 - pulse.high_started_ns.0, 10_000);
        assert_eq!(
            pulse.low_completed_ns.unwrap().0 - pulse.low_started_ns.unwrap().0,
            5_000
        );
        assert!(done.outcome.problem.unwrap().message.contains(message));
    }
}

#[test]
fn retiring_a_process_lost_while_high_requires_safe_cleanup_and_exit() {
    use crate::{Disposition, Ended, Session};
    use cam_recorder_camera_protocol::{CameraError, ExitReason, ReleaseReport};
    use cam_recorder_camera_supervisor::{CleanUpEnd, End, Exit, Failure, Outputs};

    let safe = ReleaseReport {
        triggers_stopped: Ok(()),
        acknowledgement_low: Ok(()),
        released: Ok(()),
    };
    let mut triggers = safe.clone();
    triggers.triggers_stopped = Err(CameraError::failed("still running"));
    let mut output = safe.clone();
    output.acknowledgement_low = Err(CameraError::failed("still high"));
    let mut release = safe.clone();
    release.released = Err(CameraError::failed("still held"));
    let died = Exit::Signal(9);
    let panic = "The cleanup process panicked";
    for (exit, report, exit_error, recover) in [
        (died, Some(safe.clone()), None, true),
        (died, Some(safe.clone()), Some(panic), false),
        (died, None, None, false),
        (died, Some(triggers), None, false),
        (died, Some(output), None, false),
        (died, Some(release), None, false),
        (
            Exit::Reason(ExitReason::WrongMessage),
            Some(safe),
            None,
            false,
        ),
    ] {
        let (mut bench, _root) = captured(&dies_while_high(), true, false);
        assert_eq!(bench.core.disposition, Disposition::Recovering);
        // The simulated clock can be far behind the host clock used by Session.
        bench.core.plan.limits.writers = Duration::from_nanos(u64::MAX);
        let pool = bench.cameras.pool;
        pool.reclaim_granted();
        let id = pool.id();
        let launch = LaunchId::default();
        let mut session =
            Session::with_core(bench.core, bench.run, launch.clone(), Some(id), &bench.log)
                .unwrap();
        let mut ended = Ended {
            process: End {
                launch: launch.clone(),
                failure: Some(Failure::Ended),
                exit,
                outputs: Outputs::Unknown,
                release: None,
                events: vec![],
                pool: Some(pool),
                output: Default::default(),
            },
        };
        let cleanup = report.map(|report| CleanUpEnd {
            launch: Some(launch),
            exit_error: exit_error.map(str::to_owned),
            report: Ok(report),
            output: Default::default(),
        });
        let result = session.retire(&mut ended, cleanup.as_ref());
        if recover {
            assert_eq!(result.unwrap().unwrap().id(), id);
            assert_eq!(session.disposition(), Disposition::Recovering);
        } else {
            let failure = result.unwrap_err();
            if let Some(reason) = exit_error {
                assert_eq!(failure.message, reason);
            }
            assert_eq!(session.disposition(), Disposition::Stopping);
        }
        let report = session.finish_retired();
        assert_eq!(report.outcome.summary.saved_invalid, 1);
        assert!(bench.log.close(Duration::from_secs(20)).failure.is_none());
    }
}

#[test]
fn finishing_rejects_stale_release_or_cleanup() {
    use cam_recorder_camera_supervisor::{CleanUpEnd, Outputs};

    for (managed, stale_cleanup) in [(false, false), (false, true), (true, true)] {
        let (bench, _root) = captured(&Story::default(), managed, false);
        let mut ended = safely_ended(Some(bench.cameras.pool));
        let stale = LaunchId::default();
        let expected = if stale_cleanup {
            ended.process.launch.clone()
        } else {
            stale.clone()
        };
        let cleanup = stale_cleanup.then(|| {
            ended.process.outputs = Outputs::Unknown;
            CleanUpEnd {
                launch: Some(stale),
                exit_error: None,
                report: Ok(ended.process.release.take().unwrap()),
                output: Default::default(),
            }
        });
        let mut session =
            crate::Session::with_core(bench.core, bench.run, expected, None, &bench.log).unwrap();
        if managed {
            assert!(session.retire(&mut ended, cleanup.as_ref()).is_err());
        }
        let report = session.finish(&ended, cleanup.as_ref());
        assert_eq!(
            report.outcome.problem.as_ref().unwrap().kind,
            cam_recorder_events::ErrorType::Hardware
        );
        assert_shutdown(bench.log, report, AcknowledgementOutput::Unknown);
    }
}

#[test]
fn tuning_apply_requires_the_matching_pool_and_a_clean_retirement() {
    use crate::{Disposition, Session};
    for same_pool in [true, false] {
        let (bench, _root) = captured(
            &Story {
                tuning: vec![
                    (300, Command::Unlock),
                    (350, Command::Replace(RestartPurpose::Apply)),
                ],
                ..Story::default()
            },
            true,
            false,
        );
        let pool = bench.cameras.pool;
        let id = pool.id();
        let mut ended = safely_ended(Some(pool));
        let mut session = Session::with_core(
            bench.core,
            bench.run,
            ended.process.launch.clone(),
            same_pool.then_some(id),
            &bench.log,
        )
        .unwrap();
        let retired = session.retire(&mut ended, None);
        if same_pool {
            assert_eq!(retired.unwrap().unwrap().id(), id);
            assert_eq!(
                session.disposition(),
                Disposition::Replacing(RestartPurpose::Apply)
            );
        } else {
            assert!(retired.is_err());
            assert_eq!(session.disposition(), Disposition::Stopping);
        }
        let report = session.finish_retired();
        assert!(report.outcome.problem.is_some());
        assert_shutdown(bench.log, report, AcknowledgementOutput::Low);
    }
}

mod change;
