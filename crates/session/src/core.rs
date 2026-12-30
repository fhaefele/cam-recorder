//! The state of a session and the order of everything that happens to it.
//!
//! [`Core`] is the only owner of what the session knows. Whatever happens is given to it by
//! one call after the other, with the time at which the recorder learned of it. It never
//! waits: what has to be done outside comes out as [`Effect`]s, in the order in which they
//! have to be done. So every order of events can be tested without a clock or a camera.

mod acknowledgement;
mod acquisition;
pub(crate) mod faults;
mod publication;
mod recovery;
mod requests;
mod tuning;

use std::{collections::VecDeque, num::NonZeroU64, time::Duration};

use cam_recorder_camera_protocol::{CameraError, Opened, StartCapture, StopCapture, SwitchError};
use cam_recorder_camera_supervisor::Event as CameraEvent;
use cam_recorder_events::{
    AcknowledgementOutput, CameraTiming, Capacity, ErrorType, Event, EventBody, Fault, HostNanos,
    Lifecycle, LifecycleState, Notice, PublicationMonitor, RecordingSummary, RequestGate,
    SessionFailure, ShutdownComplete, ShutdownRequested, StopReason, Stopped, TriggerEligibility,
};
use cam_recorder_images::ImagePool;
use cam_recorder_requests::{Input, StopCause};
use cam_recorder_segments::{Selector, State};
use cam_recorder_timing::CaptureId;
use cam_recorder_writer::{CapturedImage, PublishedFile};

pub use self::acquisition::Pauses;
pub(crate) use self::tuning::TuningStart;
pub use self::tuning::{Admission, RestartPurpose};
use self::{
    acknowledgement::Pulse,
    acquisition::{Capture, InputPauses},
    publication::{KeptRecording, PublishedHandoff, Recording, Stage},
    requests::Pending,
    tuning::Gate,
};
use crate::{
    files::{FilesAnswer, FilesOrder},
    plan::{Cameras, Plan, PlanError},
    resources,
    writers::{WriteJob, WriterAnswer, WriterOrder},
};

fn since(earlier: HostNanos, now: HostNanos) -> Duration {
    Duration::from_nanos(now.0.saturating_sub(earlier.0))
}

/// Something that has to be done outside of the session. None of it may block.
pub(crate) enum Effect {
    Log(Box<Event>, Option<Box<PublishedFile>>),
    Cameras(CameraOrder),
    Files(FilesOrder),
    Write(Box<WriteJob>),
    /// For the writer of the recording with this number.
    Writer(u64, WriterOrder),
    /// That writer has nothing more to do.
    WriterDone(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CameraOrder {
    Start(StartCapture),
    Stop(StopCapture),
    RaiseAcknowledgement(Duration),
    /// For the request with this number.
    FindBoundary(u64),
    LowerAcknowledgement,
}

/// Why a session was no success, apart from recordings that are not valid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub kind: ErrorType,
    pub message: String,
}

/// What is known about the outputs once the cameras are closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Closed {
    pub frame_triggers_stopped: Option<bool>,
    pub acknowledgement: AcknowledgementOutput,
}

impl Closed {
    pub fn unknown() -> Self {
        Self {
            frame_triggers_stopped: None,
            acknowledgement: AcknowledgementOutput::Unknown,
        }
    }

    /// Whether nothing is switched on any more, or never was.
    pub fn is_safe(&self) -> bool {
        self.acknowledgement == AcknowledgementOutput::NotOpened || self.outputs_off()
    }

    fn outputs_off(&self) -> bool {
        self.acknowledgement == AcknowledgementOutput::Low
            && self.frame_triggers_stopped == Some(true)
    }
}

/// How a session ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub summary: RecordingSummary,
    /// The valid and invalid recordings in the order of their acceptance.
    pub recordings: Vec<String>,
    /// The failure that determines the session status.
    pub problem: Option<Problem>,
    /// Warnings still to show at shutdown, including every late invalidation.
    pub notices: Vec<String>,
    /// Recordings that nobody has finished, with the paths of their files.
    pub unfinished: Vec<String>,
    pub pauses: Pauses,
}

/// What the caller should do after capture and while the cameras are closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    Recording,
    Recovering,
    /// A planned change with no accepted recordings left.
    Replacing(RestartPurpose),
    Stopping,
}

pub(crate) struct Core {
    pub(crate) plan: Plan,
    cameras: Cameras,
    /// This program and the camera process.
    processes: Vec<u32>,
    pool_bytes: u64,
    now: HostNanos,
    effects: VecDeque<Effect>,

    acquisition: NonZeroU64,
    capture: Capture,
    /// Exists once the counts from before the first pulse are known.
    selector: Option<Selector<CapturedImage>>,
    pending: Option<Pending>,
    /// Filename requests issued and answered, including abandoned tickets.
    asked: u64,
    answered: u64,
    /// The first replacement that started with filename requests outstanding.
    reservation_wait_since: Option<HostNanos>,
    pulse: Pulse,
    /// When we stopped frame triggers and began waiting for the last acknowledgement.
    waiting_for_pulse: Option<HostNanos>,

    /// Accepted recordings that still have a slot, oldest first.
    recordings: Vec<Recording>,
    /// Complete files whose place in the session was not reported yet.
    handoffs: Vec<PublishedHandoff>,
    stored: Vec<(u64, String)>,
    /// The files of recordings that had no result when the session was over.
    unfinished: Vec<String>,
    /// The valid recordings of this acquisition whose slots are free again.
    kept: Vec<KeptRecording>,
    summary: RecordingSummary,

    /// The faults of this acquisition, each once.
    faults: Vec<Fault>,
    /// One counter per configured camera, in the fixed order of cameras.ids.
    camera_faults: Vec<faults::CameraFaults>,
    /// Last acquisition for which we logged a shutdown request. A process loss closes
    /// the gate earlier, while its queued events still have to be judged.
    shutdown_requested: Option<NonZeroU64>,
    pub disposition: Disposition,
    /// Admission while the cameras run. A tuning drain keeps receiving groups.
    gate: Gate,
    tuning: Option<Box<tuning::Controller>>,
    /// The caller can replace an acquisition and wants interrupted windows cut.
    pub managed: bool,
    recovery: Option<recovery::Recovery>,
    /// The operator ended an episode while more camera evidence could still arrive.
    recovery_cancelled: bool,
    /// The first reason was a recording that could not be written.
    writer_failed: bool,
    /// Starts when the cameras close. A recovery keeps the same wait until it rearms.
    writer_wait_since: Option<HostNanos>,
    check_writers_at: HostNanos,
    problem: Option<Problem>,
    notices: Vec<String>,
    /// One warning per published or possibly published recording refuted later.
    invalidated: Vec<String>,
    /// A later explanation can improve the first fault, never another failure.
    fault_needs_advice: bool,
    pauses: Pauses,
    input_pauses: InputPauses,

    preview_failure_message: Option<String>,
    shown: Option<LifecycleState>,
    /// Since when the images before a request are complete and every input is watched. `None`
    /// while they are collected, whatever else the session does in that time.
    ready_since: Option<HostNanos>,
    eligible: bool,
    /// The last retirement, superseded while a replacement is opening.
    pub(crate) closed: Option<Closed>,
    pub(crate) opening: bool,
    is_over: bool,
}

impl Core {
    /// `pool_bytes` is the size of the image pool, and `camera_process` its other user.
    pub fn new(
        plan: Plan,
        pool_bytes: u64,
        camera_process: u32,
        now: HostNanos,
    ) -> Result<Self, PlanError> {
        let cameras = Cameras::new(&plan.revision, &plan.opened)?;
        Ok(Self {
            capture: Capture::new(CaptureId(1), &cameras, plan.revision.settings(), now),
            plan,
            camera_faults: vec![faults::CameraFaults::default(); cameras.ids.len()],
            cameras,
            processes: vec![std::process::id(), camera_process],
            pool_bytes,
            now,
            effects: VecDeque::new(),
            acquisition: NonZeroU64::MIN,
            selector: None,
            pending: None,
            asked: 0,
            answered: 0,
            reservation_wait_since: None,
            pulse: Pulse::Idle,
            waiting_for_pulse: None,
            recordings: Vec::new(),
            handoffs: Vec::new(),
            stored: Vec::new(),
            unfinished: Vec::new(),
            kept: Vec::new(),
            summary: RecordingSummary::default(),
            faults: Vec::new(),
            shutdown_requested: None,
            disposition: Disposition::Recording,
            gate: Gate::Open,
            tuning: None,
            managed: false,
            recovery: None,
            recovery_cancelled: false,
            writer_failed: false,
            writer_wait_since: None,
            check_writers_at: now,
            problem: None,
            notices: Vec::new(),
            invalidated: Vec::new(),
            fault_needs_advice: false,
            pauses: Pauses::default(),
            input_pauses: InputPauses::default(),
            preview_failure_message: None,
            shown: None,
            ready_since: None,
            eligible: false,
            closed: None,
            opening: false,
            is_over: false,
        })
    }

    pub fn next_effect(&mut self) -> Option<Effect> {
        self.effects.pop_front()
    }

    /// Writes an event of somebody else into the log, for example about the start.
    pub fn announce(&mut self, body: EventBody, now: HostNanos) {
        self.advance(now);
        if let Some(tuning) = &mut self.tuning {
            tuning.remember(&body);
        }
        if let EventBody::PreviewFailure(failure) = &body {
            self.preview_failure_message = Some(failure.message.clone());
        }
        self.log(body);
    }

    pub fn camera(&mut self, event: CameraEvent, now: HostNanos) {
        self.advance(now);
        self.capture_event(event);
        self.settle();
    }

    /// The camera process is of no use any more. What it had sent can still come, until
    /// [`cameras_closed`](Self::cameras_closed).
    pub fn camera_failed(&mut self, reason: &str, delivery: bool, now: HostNanos) {
        self.advance(now);
        self.capture_lost(reason, delivery);
        self.settle();
    }

    /// An order could not be sent.
    pub fn order_refused(&mut self, order: CameraOrder, reason: String, now: HostNanos) {
        self.advance(now);
        match order {
            CameraOrder::RaiseAcknowledgement(_) => {
                self.raised(Err(SwitchError {
                    error: CameraError::NotPossibleNow(reason),
                    timing: None,
                }));
            }
            // The pulse ends by itself, and the request has a deadline.
            CameraOrder::LowerAcknowledgement | CameraOrder::FindBoundary(_) => {}
            CameraOrder::Start(_) | CameraOrder::Stop(_) => self.capture_lost(&reason, false),
        }
        self.settle();
    }

    /// Nothing more comes from the cameras.
    pub fn cameras_closed(&mut self, closed: Closed, now: HostNanos) {
        self.advance(now);
        self.capture_closed(closed);
        self.writer_wait_since.get_or_insert(self.now);
        self.settle();
        match self.disposition {
            Disposition::Recovering => self.replacing(),
            Disposition::Replacing(_) => self.tuning_replacing(),
            _ => {}
        }
    }

    /// An unsuccessful open has no acquisition or recordings of its own.
    pub fn opening_closed(&mut self, closed: Closed, now: HostNanos) {
        self.advance(now);
        self.opening = false;
        self.set_outputs(closed);
        self.settle();
    }

    pub fn restart(
        &mut self,
        opened: &Opened,
        process: u32,
        request: Option<&cam_recorder_camera_protocol::OpenRequest>,
        route: &cam_recorder_events::AcknowledgementRoute,
        replacement_pool: Option<&ImagePool>,
        now: HostNanos,
    ) -> Result<(), PlanError> {
        self.advance(now);
        if self.disposition != Disposition::Recovering || !self.opening {
            return Err(PlanError::NotRecovering);
        }
        if !route.validated || route != &self.plan.route {
            return Err(PlanError::ChangedHardware);
        }
        self.plan.revision.check_request(request)?;
        let cameras = Cameras::reopened(&self.plan.revision, &self.plan.opened, opened)?;
        self.recover_pool(
            replacement_pool,
            request.ok_or(PlanError::OtherSettings)?,
            opened,
        )?;
        self.cameras = cameras;
        self.processes[1] = process;
        self.reset_capture();
        Ok(())
    }

    fn reset_capture(&mut self) {
        let id = CaptureId(self.capture.id.0 + 1);
        self.capture = Capture::new(
            id,
            &self.cameras,
            self.capture_revision().settings(),
            self.now,
        );
        self.pauses.last_group = None;
        self.faults.clear();
        self.kept.clear();
        self.shown = None;
        self.opening = false;
        self.closed = None;
    }

    pub fn input(&mut self, input: Input, now: HostNanos) {
        self.advance(now);
        match input {
            Input::Request(request) => self.requested(request),
            Input::Stop(stop) => self.stop(match stop.cause {
                StopCause::CtrlC => StopReason::CtrlC,
                StopCause::Sigterm => StopReason::Sigterm,
                StopCause::Sighup => StopReason::Sighup,
                StopCause::TerminalClosed => StopReason::TerminalClosed,
            }),
            Input::Failed(error) => {
                self.fail(
                    ErrorType::Io,
                    format!("Keys or signals cannot be read: {error}"),
                );
            }
        }
        self.settle();
    }

    pub fn files(&mut self, answer: FilesAnswer, now: HostNanos) {
        self.advance(now);
        match answer {
            FilesAnswer::Reserved { request, result } => self.reserved(request, result),
            FilesAnswer::Location(Ok(())) => {}
            FilesAnswer::Location(Err(error)) => self.fail(ErrorType::Publication, error),
        }
        self.settle();
    }

    pub fn writer(&mut self, number: u64, answer: WriterAnswer, now: HostNanos) {
        self.advance(now);
        self.writer_answered(number, answer);
        // An older writer can finish while a stopped session still collects images.
        if let Some(since) = &mut self.writer_wait_since {
            *since = self.now;
        }
        self.settle();
    }

    /// A turn between acquisitions, with no camera queue to drain.
    pub fn service(&mut self, now: HostNanos) {
        self.advance(now);
        self.settle();
    }

    /// Everything that had arrived from the cameras by `now` was given to this.
    ///
    /// Only then does a missing message mean that it was not sent. A request also waits for
    /// this, so that its boundary is the newest group.
    pub fn caught_up(&mut self, now: HostNanos, can_commit: bool) {
        self.advance(now);
        // A request whose time is over must not be accepted although everything is there now.
        self.expire_pending();
        self.watch_writers();
        self.check_links();
        self.watch_reservations();
        // The stop flag may precede the stop message. Keep servicing deadlines
        // (including the last acknowledgement) even while acceptance is blocked.
        if can_commit {
            // After the final link readings, check pending stops once more.
            self.restart_lock();
            self.start_if_waiting();
            self.reopen();
            self.decide_pending();
        }
        self.settle();
    }

    /// The session log takes no more events, so the session has to end.
    pub fn log_failed(&mut self, reason: &str, now: HostNanos) {
        self.advance(now);
        self.stop(StopReason::LogFailure);
        self.fail(
            ErrorType::Io,
            format!("The session log cannot be written: {reason}"),
        );
        self.settle();
    }

    /// Something outside of the session went wrong, and it has to end.
    pub fn failed(&mut self, problem: Problem, now: HostNanos) {
        self.advance(now);
        self.fail(problem.kind, problem.message);
        self.settle();
    }

    pub fn may_start(&self, process: u32) -> bool {
        self.closed.is_none()
            && self.processes[1] == process
            && (self.capture.waiting() || self.is_stopping())
    }

    pub fn camera_lost(&self) -> bool {
        self.capture.is_lost()
    }

    /// Whether the cameras are needed no longer.
    pub fn can_close_cameras(&self) -> bool {
        let is_captured = |one: &Recording| matches!(one.stage, Stage::Captured(_));
        self.capture.is_lost()
            || self.capture.has_ended()
                && self.disposition != Disposition::Replacing(RestartPurpose::Lock)
                // A stop flag can cancel Start before the queued reason arrives.
                // Keep servicing inputs until the replacement is cancelled.
                && !self.awaiting_lock_start()
                && !self.awaiting_change_start()
                && self.pulse.is_idle()
                && self.pending.is_none()
                && !self.recordings.iter().any(is_captured)
    }

    /// Whether every accepted recording has its result.
    pub fn is_drained(&self) -> bool {
        self.recordings.is_empty() && self.pending.is_none()
    }

    pub(crate) fn saving(&self) -> usize {
        self.recordings.iter().filter(|r| !r.has_result()).count()
    }

    pub fn writer_time_left(&self, now: HostNanos) -> Option<Duration> {
        let since = self.writer_wait_since?;
        let elapsed = Duration::from_nanos(now.0.saturating_sub(since.0));
        let limits = &self.plan.limits;
        let seconds = self.unwritten_bytes() / limits.written_bytes_per_second.max(1);
        (limits.writers + Duration::from_secs(seconds)).checked_sub(elapsed)
    }

    fn watch_writers(&mut self) {
        if self.recordings.is_empty() || self.disposition == Disposition::Recording {
            self.writer_wait_since = None;
        } else if self.disposition == Disposition::Recovering
            && self.writer_wait_since.is_some()
            && self.now >= self.check_writers_at
        {
            self.check_writers_at = HostNanos(self.now.0.saturating_add(1_000_000_000));
            if self.writer_time_left(self.now).is_none() {
                self.fail(
                    ErrorType::Publication,
                    "The writers made no progress during recovery.".into(),
                );
            }
        }
    }

    /// Bytes of images that are not written yet.
    fn unwritten_bytes(&self) -> u64 {
        let settings = self.plan.revision.settings();
        let format = settings.pixel_format;
        let images = settings.cameras.values().map(|camera| {
            let region = camera.settings.readout_region;
            region.width() * region.height() * format.bytes_per_sample() as u64
        });
        let window = u64::from(settings.recording.window.total_frames());
        images.sum::<u64>() * window * self.recordings.len() as u64
    }

    /// Tells that the session still waits for its writers.
    pub fn show_writers(&mut self, now: HostNanos) {
        self.advance(now);
        self.log(EventBody::PublicationMonitor(PublicationMonitor {
            outstanding_segments: self.recordings.len() as u64,
            resources: resources::read(&self.processes[..1]),
        }));
    }

    /// The session is over. Recordings without a result have none, and nobody knows what
    /// will become of their files. The [`outcome`](Self::outcome) is known once the last events
    /// are in the log.
    pub fn finish(&mut self, now: HostNanos, cancelled: bool) {
        self.advance(now);
        let mut unfinished = Vec::new();
        for recording in std::mem::take(&mut self.recordings) {
            if let Some(path) = recording.without_result() {
                unfinished.push(path);
            } else if let Some(handoff) = recording.into_published() {
                // Only its images were still in use.
                self.handoffs.push(handoff);
            }
        }
        self.summary.publication_failures += unfinished.len() as u64;
        if !unfinished.is_empty() {
            let files = unfinished.join(", ");
            let cause = if cancelled {
                "The operator ended the wait"
            } else {
                "The disk did not finish in time"
            };
            let reason = format!(
                "{cause}. These recordings may be incomplete or have \
                 their final name: {files}"
            );
            self.fail(ErrorType::Publication, reason);
        }
        self.report_handoffs();
        if let Some(Problem { kind, message }) = self.terminal_problem() {
            self.log(EventBody::Failure(SessionFailure {
                error_type: kind,
                message,
                diagnostic: None,
            }));
        }
        self.log(EventBody::ShutdownComplete(ShutdownComplete {
            summary: self.summary,
            stopped: self.stopped_outputs(unfinished.len()),
        }));
        self.is_over = true;
        self.unfinished = unfinished;
    }

    fn stopped_outputs(&self, outstanding: usize) -> Stopped {
        let closed = self.closed.as_ref();
        Stopped {
            acknowledgement_output: closed.map_or(AcknowledgementOutput::Unknown, |one| {
                one.acknowledgement.clone()
            }),
            frame_triggers_stopped: closed.and_then(|one| one.frame_triggers_stopped),
            outstanding_segments: outstanding as u64,
        }
    }

    /// A late invalidation matters even after successful recovery. It must not
    /// hide a later failure, including one while writing the last log events.
    fn terminal_problem(&self) -> Option<Problem> {
        self.problem.clone().or_else(|| {
            self.invalidated.first().map(|message| Problem {
                kind: ErrorType::Acquisition,
                message: message.clone(),
            })
        })
    }

    pub fn outcome(mut self) -> Outcome {
        let problem = self.terminal_problem();
        self.notices.extend(self.invalidated);
        self.notices.extend(self.input_pauses.notice());
        self.stored.sort();
        Outcome {
            summary: self.summary,
            recordings: self.stored.into_iter().map(|(_, path)| path).collect(),
            problem,
            notices: self.notices,
            unfinished: self.unfinished,
            pauses: self.pauses,
        }
    }

    /// Time does not go back for the events of a session.
    fn advance(&mut self, now: HostNanos) {
        self.now = self.now.max(now);
    }

    /// A managed session can replace cameras indefinitely. Report their advice
    /// in its own acquisition instead of collecting it until the last shutdown.
    fn acquisition_notice(&mut self, message: String) {
        if self.managed {
            self.log(EventBody::Notice(Notice { message }));
        } else {
            self.notices.push(message);
        }
    }

    /// Nothing comes after `shutdown-complete`.
    fn log(&mut self, body: EventBody) {
        self.log_with_file(body, None);
    }

    fn log_with_file(&mut self, body: EventBody, file: Option<Box<PublishedFile>>) {
        if self.is_over {
            return;
        }
        self.effects.push_back(Effect::Log(
            Box::new(Event {
                monotonic_ns: self.now,
                acquisition_index: self.acquisition,
                configuration_revision: self.plan.revision.number,
                body,
            }),
            file,
        ));
    }

    /// No further request is accepted. An open capture goes on. Only the first reason
    /// counts.
    fn stop(&mut self, reason: StopReason) {
        if self.is_stopping() {
            return;
        }
        self.close_gate();
        self.cancel_recovery(&reason);
        self.request_shutdown(reason);
    }

    fn request_shutdown(&mut self, reason: StopReason) {
        if self.shutdown_requested != Some(self.acquisition) {
            self.shutdown_requested = Some(self.acquisition);
            self.log(EventBody::ShutdownRequested(ShutdownRequested { reason }));
        }
    }

    fn can_recover(&self) -> bool {
        self.managed && self.plan.revision.settings().recording.auto_recovery && !self.is_stopping()
    }

    fn is_stopping(&self) -> bool {
        self.disposition == Disposition::Stopping
    }

    fn gate_closed(&self) -> bool {
        self.disposition != Disposition::Recording || self.gate != Gate::Open
    }

    fn close_gate(&mut self) {
        self.cancel_restart();
        self.disposition = Disposition::Stopping;
        self.ready_since = None;
        if let Some(selector) = &mut self.selector {
            selector.stop();
        }
    }

    /// Stop accepting requests and retain any secondary errors for the operator.
    fn fail(&mut self, kind: ErrorType, message: String) {
        self.close_gate();
        // A failed publication determines the status even if another error
        // stopped the cameras first. Unknown outputs still require attention.
        let unsafe_outputs = self.closed.as_ref().is_some_and(|end| !end.is_safe());
        if let Some(earlier) = &self.problem {
            let publication =
                kind == ErrorType::Publication && earlier.kind != ErrorType::Publication;
            // A capture fault can be followed by a failed release even when
            // the settings disable recovery. Keep the hardware failure visible.
            let hardware = kind == ErrorType::Hardware && earlier.kind == ErrorType::Acquisition;
            if unsafe_outputs || !(publication || hardware) {
                self.notices.push(message);
                return;
            }
        }
        if let Some(earlier) = self.problem.replace(Problem { kind, message }) {
            self.notices.push(earlier.message);
        }
        self.fault_needs_advice = false;
    }

    /// Does everything that has become possible.
    fn settle(&mut self) {
        if self.gate_closed() {
            self.refuse_pending();
        }
        self.expire_pending();
        self.watch_reservations();
        if self.is_stopping() {
            self.stop_pulses();
        }
        self.check_last_pulse();
        self.hand_over();
        self.permit();
        self.free_slots();
        self.watch_writers();
        self.check_recovery();
        self.arm_initial();
        self.watch_history();
        self.show_state();
        self.report_handoffs();
        self.finish_tuning_drain();
    }

    /// Notes since when requests count. The state that is shown does not tell this, because
    /// a full session is busy for the operator whether or not its history is full.
    fn watch_history(&mut self) {
        if self.gate_closed() {
            self.ready_since = None;
            return;
        }
        match self.selector.as_ref().map(Selector::state) {
            Some(State::Armed) if self.capture.watches_input() => {
                self.ready_since.get_or_insert(self.now);
            }
            Some(State::Armed | State::Filling) | None => self.ready_since = None,
            // The history is only collected again after these.
            Some(_) => {}
        }
    }

    pub fn capacity(&self) -> Capacity {
        match &self.selector {
            Some(selector) => selector.capacity(),
            None => {
                let capacity = self.plan.revision.settings().recording.recording_capacity;
                Capacity {
                    recording_capacity: NonZeroU64::new(capacity).unwrap_or(NonZeroU64::MIN),
                    outstanding_segments: 0,
                }
            }
        }
    }

    fn state(&self) -> Option<LifecycleState> {
        if self.awaiting_lock_start() {
            return None;
        }
        if self.filling() {
            return Some(if self.waiting_for_slot() {
                LifecycleState::WriterBusy
            } else {
                LifecycleState::Arming
            });
        }
        if self.disposition == Disposition::Recording && self.gate == Gate::Draining {
            return Some(LifecycleState::TuningDraining);
        }
        if self.gate_closed() || !self.capture.is_wanted() {
            return None;
        }
        let Some(selector) = &self.selector else {
            return Some(LifecycleState::Arming);
        };
        let capacity = selector.capacity();
        let is_full = capacity.outstanding_segments >= capacity.recording_capacity.get();
        Some(match selector.state() {
            State::Capturing => LifecycleState::CapturingPost,
            State::Filling | State::Armed if is_full || !self.pulse.is_idle() => {
                LifecycleState::WriterBusy
            }
            State::Filling => LifecycleState::Arming,
            State::Armed if !self.capture.watches_input() => LifecycleState::Arming,
            State::Armed => LifecycleState::Armed,
            State::Draining | State::Tuning | State::Recovering | State::Stopping => return None,
        })
    }

    /// Reports a change of what the session does and of whether it accepts requests.
    fn show_state(&mut self) {
        if let Some(state) = self.state()
            && self.shown.as_ref() != Some(&state)
        {
            self.shown = Some(state.clone());
            let gate = match state {
                LifecycleState::Armed => Some(RequestGate::Open),
                _ if self.gate_closed() => Some(RequestGate::Closed),
                _ => None,
            };
            self.log(EventBody::Lifecycle(Lifecycle {
                state,
                request_gate: gate,
            }));
        }
        let recording = &self.plan.revision.settings().recording;
        let has_input = recording.keyboard_enabled || recording.front_gpio_enabled;
        let selector = self.selector.as_ref();
        let is_ready = !self.gate_closed() && self.capture.watches_input();
        let eligible = is_ready && selector.is_some_and(Selector::is_eligible);
        if has_input && eligible != self.eligible {
            self.eligible = eligible;
            let outstanding_segments = self.capacity().outstanding_segments;
            self.log(EventBody::TriggerEligibility(TriggerEligibility {
                eligible,
                outstanding_segments,
            }));
        }
    }

    fn log_timing(&mut self) {
        let cameras = self.capture.deliveries.timings(&self.cameras);
        let delivery = self.capture.deliveries.recent.timing();
        self.log(EventBody::CameraTiming(CameraTiming {
            cameras,
            delivery,
            preview: None,
        }));
    }
}
