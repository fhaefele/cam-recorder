//! The loop around the state of a session.

use std::{
    fs::Metadata,
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    sync::mpsc::{self, Receiver, Sender, TryRecvError},
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{ExitReason, MonotonicNanos, Opened, ReleaseReport};
use cam_recorder_camera_supervisor::{
    CameraProcess, CleanUpEnd, End, Event as CameraEvent, Exit, Failure, LaunchId, Outputs,
};
use cam_recorder_config::AppliedSession;
use cam_recorder_events::{
    AcknowledgementOutput, AcknowledgementRoute, Capacity, ErrorType, Event, EventBody, HostNanos,
    Notice, SegmentRef, SessionLog,
};
use cam_recorder_images::{ImageLease, ImagePool, PoolId};
use cam_recorder_output::RunDirectory;
use cam_recorder_requests::{Input, StopSignals};

use crate::{
    core::{
        Admission, CameraOrder, Closed, Core, Disposition, Effect, Outcome, Problem,
        RestartPurpose, TuningStart, faults::lost_delivery,
    },
    files::{Files, FilesAnswer, FilesOrder, PendingSnapshot},
    plan::{Cameras, Plan, PlanError, Revision},
    writers::{WriterAnswer, Writers, message},
};

/// How long the loop waits for the cameras before it looks for anything else.
const TURN: Duration = Duration::from_millis(2);
/// The same while a request waits for its file name and its boundary.
const SHORT_TURN: Duration = Duration::from_micros(200);
/// Between two events that tell of unfinished recordings.
const MONITOR: Duration = Duration::from_secs(1);

const INPUTS_PER_TURN: usize = 64;

/// Takes the events of a session in their order.
///
/// It must not wait for a disk or a terminal.
pub trait EventSink {
    fn append(&mut self, event: &Event);

    /// Immediately after a writer-complete event, if the writer could read
    /// the original file's metadata. A complete recording can be invalid.
    /// Check this identity against the file opened for playback off this thread.
    fn published(&mut self, _path: &Path, _metadata: &Metadata, _segment: &SegmentRef) {}

    /// The delivered images of a validated group. At most one group may be borrowed.
    /// `finished` is when the camera process completed the copy, before delivery.
    fn offer(&mut self, _images: &ImageLease, _finished: MonotonicNanos) {}

    /// Announce the end of capture before waiting for the camera process to exit.
    fn retiring(&mut self, _disposition: Disposition) {}

    /// Update the display even in the absence of events. Its failure is only a warning.
    fn update(&mut self) -> Option<cam_recorder_events::PreviewFailure> {
        None
    }

    /// A notice from the owner, ordered after the events already queued
    /// for this turn. Also polled between acquisitions and while saving.
    fn take_notice(&mut self) -> Option<Notice> {
        None
    }

    /// Why events are lost, if that is so. The session ends then.
    fn failure(&mut self) -> Option<String>;
}

impl EventSink for &SessionLog {
    fn append(&mut self, event: &Event) {
        // `failure` tells the same.
        let _ = SessionLog::append(self, event);
    }

    fn failure(&mut self) -> Option<String> {
        SessionLog::failure(self).map(|failure| failure.to_string())
    }
}

enum Work {
    Files(FilesAnswer),
    Writer(u64, WriterAnswer),
}

/// A recording session whose cameras are open.
///
/// 1. [`announce`](Self::announce) the events of the start.
/// 2. [`capture`](Self::capture) until the cameras are closed.
/// 3. Restore the terminal, and let the supervisor clean up.
/// 4. [`finish`](Self::finish) waits for the writers.
pub struct Session<S> {
    core: Core,
    /// Only this process can supply the next shutdown evidence.
    launch: Option<LaunchId>,
    pool: Option<PoolId>,
    sink: S,
    files: Files,
    writers: Writers,
    work: Receiver<Work>,
    has_log_failed: bool,
    /// The capture loop holds the process while control uses this session.
    in_control: bool,
}

/// What is left of the cameras once they are closed.
#[derive(Debug)]
pub struct Ended {
    /// The pool is in it if the camera process can no longer write to it.
    pub process: End,
}

impl Ended {
    fn cleanup<'a>(&self, end: Option<&'a CleanUpEnd>) -> Option<&'a CleanUpEnd> {
        end.filter(|end| end.launch.as_ref() == Some(&self.process.launch))
    }
}

/// How a session ended.
pub struct Report {
    pub outcome: Outcome,
    /// `None` if the disk still keeps it.
    pub run: Option<RunDirectory>,
}

impl<S: EventSink> Session<S> {
    /// `process` has the open cameras and the image pool.
    pub fn new(
        plan: Plan,
        run: RunDirectory,
        process: &CameraProcess<'_>,
        sink: S,
    ) -> Result<Self, PlanError> {
        plan.revision.check_request(process.open_request())?;
        check_opened(process, &plan.opened)?;
        let pool_bytes = process.pool().map_or(0, ImagePool::bytes);
        let core = Core::new(plan, pool_bytes, process.id(), now())?;
        Self::with_core(
            core,
            run,
            process.launch().clone(),
            process.pool().map(ImagePool::id),
            sink,
        )
    }

    pub(crate) fn with_core(
        core: Core,
        run: RunDirectory,
        launch: LaunchId,
        pool: Option<PoolId>,
        sink: S,
    ) -> Result<Self, PlanError> {
        let (sender, work) = mpsc::channel();
        let answer = |sender: &Sender<Work>| sender.clone();
        let files = answer(&sender);
        let files = Files::start(run, move |answer| {
            // Without a session nobody needs the answer.
            let _ = files.send(Work::Files(answer));
        });
        let workers = core.plan.revision.settings().recording.writer_workers;
        let writers = Writers::start(workers, move |number, answer| {
            let _ = sender.send(Work::Writer(number, answer));
        });
        Ok(Self {
            launch: Some(launch),
            pool,
            core,
            sink,
            files: files.map_err(PlanError::Thread)?,
            writers: writers.map_err(PlanError::Thread)?,
            work,
            has_log_failed: false,
            in_control: false,
        })
    }

    /// Call before the first capture to handle recovery and cut interrupted windows
    /// even when the settings forbid another start.
    pub fn enable_recovery(&mut self) {
        self.core.managed = true;
    }

    /// Attach the optional tuning controller before announcing startup.
    pub fn set_admission(&mut self, admission: impl Admission + 'static) -> Result<(), PlanError> {
        self.core.set_admission(admission)
    }

    /// Synchronously close admission for an accepted Unlock. Keep capturing
    /// until any accepted post windows and their publications finish.
    pub fn begin_tuning(&mut self) {
        self.core.begin_tuning(now());
    }

    /// Whether a pending Drain may complete.
    pub fn tuning_drained(&self) -> bool {
        self.core.tuning_drained()
    }

    /// Queue Stop in the active capture loop. Lock restarts the same process,
    /// while hardware changes return it to the caller for retirement.
    pub fn retire_for_tuning(&mut self, purpose: RestartPurpose, operation: String) -> bool {
        // An abandoned write or ticket may still occupy the sole worker
        // that next has to reserve a recording. Restoration stays possible.
        if purpose != RestartPurpose::Restore && self.directory_busy() {
            return false;
        }
        self.core.retire_for_tuning(purpose, operation, now())
    }

    pub fn disposition(&self) -> Disposition {
        self.core.disposition
    }

    /// Time of the first fault, including teardown and any further faults before Armed.
    pub fn recovery_since(&self) -> Option<HostNanos> {
        self.core.recovery_since()
    }

    /// Close a replacement that finished its greeting after a stop or deadline.
    /// No opening was attempted. Retire this launch as usual because even a
    /// process that received no open request can give a contradictory report.
    pub fn close_before_open(&mut self, process: CameraProcess<'_>) -> Ended {
        if self.launch.is_none() && self.core.closed.is_some() && process.open_request().is_none() {
            self.launch = Some(process.launch().clone());
            self.core.opening = true;
        } else {
            self.reject_process("Unexpected process while cancelling a camera launch");
        }
        Ended {
            process: process.finish(),
        }
    }

    /// Register the new process before asking it to open the cameras.
    /// Each attempt must end with either a successful restart or retirement.
    pub fn opening(&mut self, process: &CameraProcess<'_>) -> Result<(), PlanError> {
        self.opening_for(process.launch().clone())
    }

    pub(crate) fn opening_for(&mut self, launch: LaunchId) -> Result<(), PlanError> {
        let result = self.core.opening();
        if result.is_ok() {
            self.launch = Some(launch);
        } else if self.disposition() != Disposition::Stopping {
            self.reject_process("The previous camera process was not retired before opening");
        }
        result
    }

    /// Log a retryable opening failure after the process has safely closed.
    pub fn retry(&mut self, reason: String) {
        if self.core.opening {
            self.core.opening_closed(Closed::unknown(), now());
        } else {
            self.core.retry(reason, now());
        }
        self.perform(None);
    }

    /// Whether the directory worker still owes the session a snapshot or
    /// a reservation, or has stopped. Do not rearm while this is true.
    pub fn directory_busy(&self) -> bool {
        self.files.directory_busy()
    }

    /// Whether a snapshot write or its answer is still outstanding. Even
    /// after a timeout, wait to rearm until the worker that reserves recording
    /// names has finished the write.
    pub fn snapshot_pending(&self) -> bool {
        self.files.snapshot_pending()
    }

    /// Queue the effective settings for a candidate revision while images are
    /// stopped. Keep servicing the session and poll the returned handle until
    /// completion. Abandon the handle on stop or loss of the camera action.
    pub fn save_snapshot(
        &mut self,
        revision: u32,
        applied: AppliedSession,
        limit: Duration,
    ) -> Result<PendingSnapshot, String> {
        if self.disposition() != Disposition::Replacing(RestartPurpose::Apply)
            || !self.core.closed.as_ref().is_some_and(Closed::is_safe)
            || !self.core.is_drained()
        {
            return Err("settings can only be saved during a stopped Apply".into());
        }
        if u64::from(revision) <= self.core.plan.revision.number {
            return Err("the settings revision must increase".into());
        }
        if limit.is_zero() {
            return Err("the settings snapshot needs a positive time limit".into());
        }
        let deadline = Instant::now()
            .checked_add(limit)
            .ok_or("the settings snapshot deadline is out of range")?;
        self.files.save_snapshot(revision, applied, deadline)
    }

    /// For starting optional services and forwarding camera output between captures.
    pub fn sink_mut(&mut self) -> &mut S {
        &mut self.sink
    }

    /// Writes an event of the start or of the end into the log, in its place between the
    /// others.
    pub fn announce(&mut self, body: EventBody) {
        self.core.announce(body, now());
        self.perform(None);
    }

    /// Ends the session because something else went wrong. Accepted recordings are finished.
    pub fn fail(&mut self, problem: Problem) {
        self.core.failed(problem, now());
        self.perform(None);
    }

    /// Starts the pulses, records until somebody or something ends that, and closes the
    /// cameras.
    ///
    /// This does not wait for the writers, so the hardware is safe before the disk is.
    pub fn capture(&mut self, process: CameraProcess<'_>, inputs: &Receiver<Input>) -> Ended {
        self.capture_using(process, Inputs::new(inputs, None), None)
    }

    /// Like [`capture`](Self::capture), with the signals that own this receiver. Their
    /// stop flag also counts while a signal or a terminal stop is on its way to the queue.
    pub fn capture_with_signals(
        &mut self,
        process: CameraProcess<'_>,
        inputs: &Receiver<Input>,
        signals: &StopSignals,
    ) -> Ended {
        self.capture_using(
            process,
            Inputs::new(inputs, Some(&|| signals.is_stopping())),
            None,
        )
    }

    /// Like [capture_with_signals](Self::capture_with_signals), servicing the
    /// owner before the first Start and before each turn's input decisions.
    /// A pending stop takes precedence. The callback must do bounded,
    /// nonblocking work. Announcements and camera orders are delivered in
    /// order after it returns, while the loop still owns the live process.
    pub fn capture_with_control(
        &mut self,
        process: CameraProcess<'_>,
        inputs: &Receiver<Input>,
        signals: &StopSignals,
        mut control: impl FnMut(&mut Self),
    ) -> Ended {
        self.capture_using(
            process,
            Inputs::new(inputs, Some(&|| signals.is_stopping())),
            Some(&mut control),
        )
    }

    fn capture_using(
        &mut self,
        mut process: CameraProcess<'_>,
        mut inputs: Inputs<'_>,
        control: Option<&mut dyn FnMut(&mut Self)>,
    ) -> Ended {
        let run = AssertUnwindSafe(|| {
            if self.launch.as_ref() != Some(process.launch())
                || !self.core.may_start(process.id())
                || self.pool.is_none()
                || process.pool().map(ImagePool::id) != self.pool
            {
                self.reject_process("Unexpected camera process or image pool");
                return;
            }
            self.run(&mut process, &mut inputs, control)
        });
        if let Err(panic) = catch_unwind(run) {
            let reason = format!("internal error: {}", message(&*panic));
            self.core.camera_failed(&reason, false, now());
        }
        self.sink.retiring(self.core.disposition);
        let mut end = if self.disposition() == Disposition::Stopping
            && self.core.is_drained()
            && !self.core.camera_lost()
        {
            process.finish_retiring_pool()
        } else {
            // Writers and replacement processes still need the original slots.
            process.finish()
        };
        if let Some(failure) = &end.failure
            && !self.core.camera_lost()
        {
            self.core
                .camera_failed(&failure.to_string(), lost_delivery(failure), now());
        }
        for event in end.events.drain(..) {
            self.core.camera(event, now());
            self.perform(None);
        }
        self.perform(None);
        Ended { process: end }
    }

    fn run(
        &mut self,
        process: &mut CameraProcess<'_>,
        inputs: &mut Inputs<'_>,
        mut control: Option<&mut dyn FnMut(&mut Self)>,
    ) {
        // A stop that came during the start counts.
        self.check_log();
        self.take_answers();
        if let Some(action) = &mut control {
            self.control_turn(inputs, action);
            self.perform_effects(Some(process));
        }
        let mut can_wait = inputs.take(&mut self.core, true, now);
        self.perform(Some(process));
        while !self.core.can_close_cameras() {
            let turn = if !can_wait {
                Duration::ZERO
            } else if self.core.is_deciding() {
                SHORT_TURN
            } else {
                TURN
            };
            let mut cameras_idle = self.next_camera(process, inputs, turn);
            self.perform(Some(process));
            self.check_log();
            if let Some(action) = &mut control
                && self.control_turn(inputs, action)
            {
                self.perform_effects(Some(process));
                // Even a nonblocking callback may have been preempted. Do
                // not commit against an empty queue observed before it ran.
                if cameras_idle && !self.core.can_close_cameras() {
                    cameras_idle = self.next_camera(process, inputs, Duration::ZERO);
                }
            }
            can_wait = inputs.take(&mut self.core, cameras_idle, now) && cameras_idle;
            self.take_answers();
            self.perform(Some(process));
        }
    }

    /// Whether no camera message was waiting when this returned.
    fn next_camera(
        &mut self,
        process: &mut CameraProcess<'_>,
        inputs: &Inputs<'_>,
        turn: Duration,
    ) -> bool {
        match process.next(Instant::now() + turn) {
            Ok(Some(event)) => {
                match &event {
                    // A candidate may have new geometry. Never lend its
                    // images to the previous preview before Start succeeds.
                    CameraEvent::Group(group) if self.core.images_started() => {
                        self.sink.offer(&group.images, group.finished);
                    }
                    // The signal may have arrived while next() was waiting.
                    // Keep the queued Stop as the source of its actual cause.
                    CameraEvent::Started(_) if inputs.stop_pending() => {
                        self.core.cancel_pending_start();
                    }
                    _ => {}
                }
                self.core.camera(event, now());
            }
            Ok(None) => return true,
            Err(failure) => {
                self.core
                    .camera_failed(&failure.to_string(), lost_delivery(&failure), now());
            }
        }
        false
    }

    fn control_turn(&mut self, inputs: &Inputs<'_>, control: &mut dyn FnMut(&mut Self)) -> bool {
        // The controller still sees the preview until the process retires.
        // Do not let a queued EndRegionEdit compete with automatic recovery.
        if inputs.stop_pending()
            || (self.disposition() == Disposition::Recovering && self.previewing())
            || self.disposition() == Disposition::Stopping
            || self.core.camera_lost()
        {
            return false;
        }
        self.in_control = true;
        let result = catch_unwind(AssertUnwindSafe(|| control(self)));
        self.in_control = false;
        if let Err(panic) = result {
            // The cameras still work. Finish any accepted post window and
            // acknowledgement before closing them in the usual way.
            self.core.failed(
                Problem {
                    kind: ErrorType::Internal,
                    message: format!("Session control failed: {}", message(&*panic)),
                },
                now(),
            );
        }
        true
    }

    /// One nonblocking turn while waiting to open, or for the answer to an open.
    pub fn service(&mut self, inputs: &Receiver<Input>) -> Disposition {
        self.check_log();
        self.take_answers();
        Inputs::new(inputs, None).take(&mut self.core, false, now);
        self.core.service(now());
        self.perform(None);
        self.disposition()
    }

    fn check_log(&mut self) {
        if !self.has_log_failed
            && let Some(reason) = self.sink.failure()
        {
            self.has_log_failed = true;
            self.core.log_failed(&reason, now());
        }
    }

    fn take_answers(&mut self) {
        while let Ok(answer) = self.work.try_recv() {
            self.take_answer(answer);
        }
    }

    fn take_answer(&mut self, answer: Work) {
        match answer {
            Work::Files(answer) => {
                self.files.received(&answer);
                self.core.files(answer, now());
            }
            Work::Writer(number, answer) => self.core.writer(number, answer, now()),
        }
    }

    /// Does what the session wants to have done, in this order.
    fn perform(&mut self, process: Option<&mut CameraProcess<'_>>) {
        // announce() and fail() normally flush immediately between captures.
        // Inside control they must leave even earlier orders for the live process.
        if self.in_control {
            return;
        }
        if let Some(failure) = self.sink.update() {
            self.core
                .announce(EventBody::PreviewFailure(failure), now());
        }
        if let Some(notice) = self.sink.take_notice() {
            self.core.announce(EventBody::Notice(notice), now());
        }
        self.perform_effects(process);
    }

    fn perform_effects(&mut self, mut process: Option<&mut CameraProcess<'_>>) {
        while let Some(effect) = self.core.next_effect() {
            match effect {
                Effect::Log(event, file) => {
                    self.sink.append(&event);
                    if let (EventBody::WriterComplete(report), Some(file)) = (&event.body, file) {
                        self.sink
                            .published(&file.path, &file.metadata, &report.segment);
                    }
                    self.check_log();
                }
                Effect::Cameras(_) if self.core.camera_lost() => {}
                Effect::Cameras(order) => {
                    let result = match &mut process {
                        // The request and pulse were queued together. A failed
                        // log must prevent the rise but never a stop or a fall.
                        Some(_)
                            if self.has_log_failed
                                && matches!(order, CameraOrder::RaiseAcknowledgement(_)) =>
                        {
                            Err("the session log cannot record the request".to_owned())
                        }
                        Some(process) => send(process, order),
                        None => Err("the cameras are closed".to_owned()),
                    };
                    if let Err(reason) = result {
                        self.core.order_refused(order, reason, now());
                    }
                }
                Effect::Files(order) => self.files.order(order),
                Effect::Write(job) => self.writers.write(*job),
                Effect::Writer(number, order) => self.writers.order(number, order),
                Effect::WriterDone(number) => self.writers.forget(number),
            }
        }
    }

    /// An unannounced process may have changed the outputs after the last retirement.
    fn reject_process(&mut self, message: &str) -> Problem {
        self.launch = None;
        let problem = Problem {
            kind: ErrorType::Hardware,
            message: message.into(),
        };
        self.fail(problem.clone());
        if self.core.closed.as_ref().is_some_and(Closed::is_safe) {
            self.core.opening_closed(Closed::unknown(), now());
            self.perform(None);
        }
        problem
    }

    /// After capture and Supervisor::settle. Returns the same pool, with all writer
    /// leases intact, only when another opening is allowed. Also report the end of
    /// an unsuccessful open before restart. In that case the caller still holds
    /// the pool and gets None. Check disposition before retrying.
    pub fn retire(
        &mut self,
        ended: &mut Ended,
        clean_up: Option<&CleanUpEnd>,
    ) -> Result<Option<ImagePool>, Problem> {
        let end = &ended.process;
        if self.launch.take().as_ref() != Some(&end.launch) {
            return Err(self.reject_process(
                "The shutdown report does not belong to the current camera process",
            ));
        }
        let clean_up = ended.cleanup(clean_up);
        let reusable = end
            .pool
            .as_ref()
            .is_some_and(|pool| Some(pool.id()) == self.pool && pool.usage().granted == 0);
        let attempt = self.core.opening;
        let replacing = matches!(self.disposition(), Disposition::Replacing(_));
        if !attempt && self.core.closed.is_some() {
            return Err(self.reject_process("No camera process is awaiting retirement"));
        }
        // The last verified shutdown still describes the board.
        if attempt
            && end.outputs == Outputs::Untouched
            && end.pool.is_none()
            && end.exit == Exit::Reason(ExitReason::Finished)
            && end.failure.is_none()
            && end.release.is_none()
            && let Some(previous) = &self.core.closed
            && previous.is_safe()
        {
            self.core.opening_closed(previous.clone(), now());
            self.perform(None);
            return Ok(None);
        }
        let mut state = closed(ended, clean_up);
        if end.outputs == Outputs::Untouched {
            state.acknowledgement = AcknowledgementOutput::Unknown;
        }
        let problem = if matches!(end.failure, Some(Failure::WrongMessage(_))) {
            Some("The camera process broke the protocol, so acquisition cannot restart")
        } else if attempt && (end.failure.is_some() || end.pool.is_some()) {
            Some("Unexpected process failure or image pool during recovery open")
        } else if let Some(reason) = clean_up.and_then(|end| end.exit_error.as_deref()) {
            Some(reason)
        } else if !safe_release(end.exit, end.outputs, end.release.as_ref(), clean_up) {
            Some("Camera release or process exit did not establish a safe restart")
        } else if replacing
            && (end.failure.is_some() || end.exit != Exit::Reason(ExitReason::Finished))
        {
            Some("The camera process failed during a planned restart")
        } else if !attempt
            && (self.disposition() == Disposition::Recovering || replacing)
            && !reusable
        {
            Some("The original image pool was not returned with all grants reclaimed")
        } else {
            None
        };
        // A panic always forbids recovery. When the prior acquisition
        // released the board safely, it failed while recording, not closing.
        let panic_after_capture = !attempt
            && end.exit == Exit::Reason(ExitReason::Panicked)
            && !matches!(end.failure, Some(Failure::WrongMessage(_)))
            && released(end.outputs, end.release.as_ref(), clean_up);
        let problem = problem.map(|message| {
            if panic_after_capture {
                Problem {
                    kind: ErrorType::Acquisition,
                    message: "The camera process panicked during acquisition".into(),
                }
            } else {
                Problem {
                    kind: ErrorType::Hardware,
                    message: message.into(),
                }
            }
        });
        if let Some(problem) = &problem {
            self.fail(problem.clone());
        }
        if !attempt {
            self.core.cameras_closed(state, now());
        } else {
            self.core.opening_closed(state, now());
        }
        self.perform(None);
        if let Some(problem) = problem {
            return Err(problem);
        }
        Ok(
            if matches!(
                self.disposition(),
                Disposition::Recovering | Disposition::Replacing(_)
            ) {
                ended.process.pool.take()
            } else {
                None
            },
        )
    }

    /// The new baseline is usable, including after a recovery in tuning.
    pub fn images_started(&self) -> bool {
        self.core.images_started()
    }

    /// Check the announced process's own reply before tuning can propose a
    /// restore. A refusal may still identify a different camera or channel.
    pub fn check_tuning_identity(&self, process: &CameraProcess<'_>) -> Result<(), PlanError> {
        if !self.core.opening || self.launch.as_ref() != Some(process.launch()) {
            return Err(PlanError::NotRecovering);
        }
        let reply = match (process.opened(), process.refusal()) {
            (Some(opened), None) => Ok(opened),
            (None, Some(refusal)) => Err(refusal),
            _ => return Err(PlanError::InvalidOpenReply),
        };
        Cameras::check_identity(&self.core.plan.opened, reply)
    }

    /// The proposal could not be used. Retire the opening before this call,
    /// even if the cameras opened successfully but snapshot creation failed.
    pub fn restore_after_refusal(&mut self, message: String) -> Result<(), PlanError> {
        if self.launch.is_some() {
            return Err(PlanError::NotRecovering);
        }
        self.core.restore_after_refusal(message, now())?;
        self.perform(None);
        Ok(())
    }

    /// A confirmed temporary acquisition still needs its recording settings
    /// back, including after camera loss and unsuccessful recovery attempts.
    pub fn previewing(&self) -> bool {
        self.core.previewing()
    }

    /// After handing the pool to the announced process, prepare its first
    /// start. Supply a new revision for Apply, temporary settings numbered
    /// like the current revision for Preview, and neither for Restore.
    /// Only a usable baseline and [`Admission::started`] publish the events.
    pub fn replace_for_tuning(
        &mut self,
        process: &CameraProcess<'_>,
        opened: &Opened,
        route: &AcknowledgementRoute,
        revision: Option<Revision>,
        events: Vec<EventBody>,
    ) -> Result<(), PlanError> {
        if !self.core.opening || self.launch.as_ref() != Some(process.launch()) {
            self.reject_process("This replacement process was not announced");
            return Err(PlanError::NotRecovering);
        }
        if self.disposition() == Disposition::Stopping {
            return Err(PlanError::NotRecovering);
        }
        let result = check_opened(process, opened).and_then(|actual| {
            let pool = process.pool().ok_or(PlanError::OtherSettings)?;
            if revision.is_some() && (self.directory_busy() || Some(pool.id()) == self.pool) {
                return Err(PlanError::OtherSettings);
            }
            self.core.stage_for_tuning(
                TuningStart {
                    process: process.id(),
                    opened: actual,
                    request: process.open_request().ok_or(PlanError::OtherSettings)?,
                    pool,
                    route,
                    revision,
                    events,
                },
                now(),
            )?;
            self.pool = Some(pool.id());
            Ok(())
        });
        if let Err(error) = &result {
            self.fail(Problem {
                kind: ErrorType::Hardware,
                message: error.to_string(),
            });
        }
        result
    }

    /// Check the newly opened group against the original before handing over the
    /// pool. Only capture starts the pulses.
    pub fn restart(
        &mut self,
        opened: &Opened,
        process: &CameraProcess<'_>,
        route: &AcknowledgementRoute,
    ) -> Result<(), PlanError> {
        self.restart_with_pool(opened, process, route, None)
    }

    /// After losing a temporary full-sensor acquisition, bind a fresh pool
    /// for the committed settings. Hand it over only after this succeeds.
    pub fn restart_after_preview(
        &mut self,
        opened: &Opened,
        process: &CameraProcess<'_>,
        route: &AcknowledgementRoute,
        images: &ImagePool,
    ) -> Result<(), PlanError> {
        self.restart_with_pool(opened, process, route, Some(images))
    }

    fn restart_with_pool(
        &mut self,
        opened: &Opened,
        process: &CameraProcess<'_>,
        route: &AcknowledgementRoute,
        images: Option<&ImagePool>,
    ) -> Result<(), PlanError> {
        if !self.core.opening || self.launch.as_ref() != Some(process.launch()) {
            self.reject_process("This replacement process was not announced");
            return Err(PlanError::NotRecovering);
        }
        if self.disposition() == Disposition::Stopping {
            return Err(PlanError::NotRecovering);
        }
        let result = check_opened(process, opened).and_then(|actual| {
            if images.is_some_and(|pool| Some(pool.id()) == self.pool || process.pool().is_some()) {
                return Err(PlanError::OtherSettings);
            }
            self.core.restart(
                actual,
                process.id(),
                process.open_request(),
                route,
                images,
                now(),
            )?;
            if let Some(pool) = images {
                self.pool = Some(pool.id());
            }
            Ok(())
        });
        if let Err(error) = &result {
            self.fail(Problem {
                kind: ErrorType::Hardware,
                message: error.to_string(),
            });
        }
        result
    }

    pub fn capacity(&self) -> Capacity {
        self.core.capacity()
    }

    /// Waits for the recordings that are still being written, and ends the log.
    /// With recovery enabled, only [retire](Self::retire) supplies shutdown evidence.
    /// The arguments here apply to a single capture without recovery.
    ///
    /// `clean_up` is what the supervisor has [done](cam_recorder_camera_supervisor::Supervisor::settle)
    /// after the camera process could not leave the outputs safe.
    pub fn finish(self, ended: &Ended, clean_up: Option<&CleanUpEnd>) -> Report {
        self.finish_until(ended, clean_up, |_, _| false)
    }

    /// Like [`finish`](Self::finish), but lets the caller end a stalled writer wait.
    /// The callback gets the event sink and the number still awaiting a result.
    /// Only the session can withdraw publication permissions and count the unfinished files.
    pub fn finish_until(
        mut self,
        ended: &Ended,
        clean_up: Option<&CleanUpEnd>,
        stop_waiting: impl FnMut(&mut S, usize) -> bool,
    ) -> Report {
        if !self.core.managed
            && self.core.closed.is_none()
            && self.launch.as_ref() == Some(&ended.process.launch)
        {
            self.core
                .cameras_closed(closed(ended, ended.cleanup(clean_up)), now());
            self.perform(None);
        }
        self.finish_retired_until(stop_waiting)
    }

    /// Drain all writers once, after the last retirement.
    pub fn finish_retired(self) -> Report {
        self.finish_retired_until(|_, _| false)
    }

    /// The callback gets the event sink and the number still awaiting a result.
    pub fn finish_retired_until(
        mut self,
        stop_waiting: impl FnMut(&mut S, usize) -> bool,
    ) -> Report {
        if self.core.opening {
            self.core.opening_closed(Closed::unknown(), now());
            self.perform(None);
        } else if self.core.closed.is_none() {
            self.core.cameras_closed(Closed::unknown(), now());
            self.perform(None);
        }
        if matches!(self.disposition(), Disposition::Replacing(_)) {
            self.fail(Problem {
                kind: ErrorType::Acquisition,
                message: "Camera tuning ended before replacement".into(),
            });
        }
        if self.disposition() == Disposition::Recovering {
            self.fail(Problem {
                kind: ErrorType::Acquisition,
                message: "Camera recovery ended before completion".into(),
            });
        }
        let cancelled = self.wait_for_writers(stop_waiting);
        self.check_location();
        self.core.finish(now(), cancelled);
        // No more events can be announced after shutdown-complete.
        self.perform_effects(None);
        // Threads that still write have to see that nobody permits anything any more.
        drop(self.writers);
        let run = self.files.close(self.core.plan.limits.files);
        Report {
            // The last events may have been the first ones that nobody could write.
            outcome: self.core.outcome(),
            run,
        }
    }

    fn wait_for_writers(&mut self, mut stop_waiting: impl FnMut(&mut S, usize) -> bool) -> bool {
        self.take_answers();
        self.perform(None);
        while !self.core.is_drained() {
            if stop_waiting(&mut self.sink, self.core.saving()) {
                return true;
            }
            let Some(rest) = self.core.writer_time_left(now()) else {
                break;
            };
            match self.work.recv_timeout(rest.min(MONITOR)) {
                Ok(answer) => self.take_answer(answer),
                Err(_) => {
                    // This also frees slots whose images were in use for a moment longer.
                    self.core.service(now());
                    self.core.show_writers(now());
                }
            }
            self.perform(None);
        }
        false
    }

    /// The events name the recordings by their path, so it has to be right at the end.
    fn check_location(&mut self) {
        self.files.order(FilesOrder::CheckLocation);
        let deadline = Instant::now() + self.core.plan.limits.files;
        while let Some(rest) = deadline.checked_duration_since(Instant::now()) {
            let Ok(answer) = self.work.recv_timeout(rest) else {
                break;
            };
            let is_location = matches!(answer, Work::Files(FilesAnswer::Location(_)));
            self.take_answer(answer);
            self.perform(None);
            if is_location {
                return;
            }
        }
        let message = "The disk did not say whether the run directory is still in its place.";
        self.fail(Problem {
            kind: ErrorType::Timeout,
            message: message.into(),
        });
    }
}

/// Bind the plan and the caller's startup events to the same hardware readback.
fn check_opened<'a>(
    process: &'a CameraProcess<'_>,
    supplied: &Opened,
) -> Result<&'a Opened, PlanError> {
    let actual = process.opened().ok_or(PlanError::OtherSettings)?;
    if actual.applied != supplied.applied {
        return Err(PlanError::OtherSettings);
    }
    if actual != supplied {
        return Err(PlanError::ChangedHardware);
    }
    Ok(actual)
}

/// A stop can be behind a burst of keys, or arrive while waiting for the cameras.
pub(crate) struct Inputs<'a> {
    queue: &'a Receiver<Input>,
    stopping: Option<&'a dyn Fn() -> bool>,
    disconnected: bool,
}

impl<'a> Inputs<'a> {
    pub fn new(queue: &'a Receiver<Input>, stopping: Option<&'a dyn Fn() -> bool>) -> Self {
        Self {
            queue,
            stopping,
            disconnected: false,
        }
    }

    fn stop_pending(&self) -> bool {
        self.stopping.is_some_and(|stop| stop())
    }

    /// Return whether the loop can wait. A full batch yields to cameras and files first.
    pub fn take(
        &mut self,
        core: &mut Core,
        cameras_idle: bool,
        now: impl Fn() -> HostNanos,
    ) -> bool {
        for index in 0..INPUTS_PER_TURN {
            let input = self.queue.try_recv();
            // Decide immediately after checking both queues. Processing a batch of keys
            // first could leave the camera inbox stale again.
            if index == 0 && cameras_idle {
                let clear = match &input {
                    Err(TryRecvError::Empty) => !self.stop_pending(),
                    // A plain receiver cannot rule out a stop behind this key.
                    Ok(Input::Request(_)) => self.stopping.is_some_and(|stop| !stop()),
                    _ => false,
                };
                core.caught_up(now(), clear);
            }
            match input {
                Ok(input) => core.input(input, now()),
                Err(TryRecvError::Empty) => return index == 0,
                Err(error @ TryRecvError::Disconnected) => {
                    if !std::mem::replace(&mut self.disconnected, true) {
                        let error = io::Error::new(io::ErrorKind::BrokenPipe, error);
                        core.input(Input::Failed(error), now());
                    }
                    return true;
                }
            }
        }
        false
    }
}

fn send(process: &mut CameraProcess<'_>, order: CameraOrder) -> Result<(), String> {
    let sent = match order {
        CameraOrder::Start(start) => process.start_capture(start),
        CameraOrder::Stop(stop) => process.stop_capture(stop),
        CameraOrder::RaiseAcknowledgement(length) => process.pulse_acknowledgement(length),
        CameraOrder::FindBoundary(request) => process.find_boundary(request),
        CameraOrder::LowerAcknowledgement => {
            process.lower_acknowledgement();
            Ok(())
        }
    };
    sent.map_err(|error| error.to_string())
}

fn safe_release(
    exit: Exit,
    outputs: Outputs,
    release: Option<&ReleaseReport>,
    cleanup: Option<&CleanUpEnd>,
) -> bool {
    // A final report is still evidence about the outputs, but a crash
    // after sending it leaves no independent proof of a clean exit.
    if release.is_some() && exit != Exit::Reason(ExitReason::Finished) {
        return false;
    }
    match exit {
        Exit::StillRunning
        | Exit::Reason(
            ExitReason::Panicked
            | ExitReason::ImageMemory
            | ExitReason::WrongMessage
            | ExitReason::OtherVersion
            | ExitReason::OutputsUnknown,
        ) => false,
        _ => released(outputs, release, cleanup),
    }
}

fn released(
    outputs: Outputs,
    release: Option<&ReleaseReport>,
    cleanup: Option<&CleanUpEnd>,
) -> bool {
    if let Some(report) = release {
        outputs == Outputs::Safe && report.outputs_are_safe() && report.released.is_ok()
    } else {
        outputs == Outputs::Unknown && cleanup.is_some_and(CleanUpEnd::is_complete)
    }
}

/// What is known about the outputs.
fn closed(ended: &Ended, clean_up: Option<&CleanUpEnd>) -> Closed {
    if ended.process.exit == Exit::StillRunning {
        return Closed::unknown();
    }
    let is_safe = match ended.process.outputs {
        Outputs::Safe => ended
            .process
            .release
            .as_ref()
            .is_some_and(ReleaseReport::outputs_are_safe),
        Outputs::Untouched => {
            return Closed {
                frame_triggers_stopped: None,
                acknowledgement: AcknowledgementOutput::NotOpened,
            };
        }
        Outputs::Unknown => clean_up.is_some_and(CleanUpEnd::outputs_are_safe),
    };
    Closed {
        frame_triggers_stopped: is_safe.then_some(true),
        acknowledgement: if is_safe {
            AcknowledgementOutput::Low
        } else {
            AcknowledgementOutput::Unknown
        },
    }
}

fn now() -> HostNanos {
    HostNanos(MonotonicNanos::now().0)
}

#[test]
fn cleanup_after_death_cannot_excuse_a_failed_release_or_protocol_error() {
    let report = ReleaseReport {
        triggers_stopped: Ok(()),
        acknowledgement_low: Ok(()),
        released: Ok(()),
    };
    let cleanup = CleanUpEnd {
        launch: None,
        exit_error: None,
        report: Ok(report.clone()),
        output: Default::default(),
    };
    for exit in [
        Exit::Signal(9),
        Exit::Code(100),
        Exit::Reason(ExitReason::Hung),
        Exit::Reason(ExitReason::Terminated),
        Exit::Reason(ExitReason::RecorderGone),
    ] {
        assert!(!safe_release(exit, Outputs::Safe, Some(&report), None));
    }
    let died = Exit::Signal(9);
    assert!(safe_release(died, Outputs::Unknown, None, Some(&cleanup)));
    assert!(!safe_release(died, Outputs::Unknown, None, None));
    assert!(!safe_release(
        died,
        Outputs::Untouched,
        None,
        Some(&cleanup)
    ));
    assert!(safe_release(
        Exit::Reason(ExitReason::Finished),
        Outputs::Safe,
        Some(&report),
        None
    ));
    for exit in [
        Exit::StillRunning,
        Exit::Reason(ExitReason::Panicked),
        Exit::Reason(ExitReason::ImageMemory),
        Exit::Reason(ExitReason::WrongMessage),
    ] {
        assert!(!safe_release(exit, Outputs::Unknown, None, Some(&cleanup)));
    }
    for i in 0..3 {
        let mut bad = report.clone();
        let failed = [
            &mut bad.triggers_stopped,
            &mut bad.acknowledgement_low,
            &mut bad.released,
        ];
        *failed[i] = Err(cam_recorder_camera_protocol::CameraError::failed("failure"));
        assert!(!safe_release(
            died,
            Outputs::Safe,
            Some(&bad),
            Some(&cleanup)
        ));
        let failed = CleanUpEnd {
            launch: None,
            exit_error: None,
            report: Ok(bad),
            output: Default::default(),
        };
        assert!(!safe_release(died, Outputs::Unknown, None, Some(&failed)));
    }
}

#[cfg(test)]
mod control_tests {
    use super::*;
    use cam_recorder_events::NoFacts;
    use cam_recorder_requests::{StopCause, StopRequest};
    use std::cell::Cell;

    fn with_session(test: impl FnOnce(&mut Session<&SessionLog>)) {
        let (core, run, log, _root) = crate::tests::for_control_turn();
        let mut session = Session::with_core(core, run, LaunchId::default(), None, &log).unwrap();
        test(&mut session);
        let limit = Duration::from_secs(20);
        assert!(session.files.close(limit).is_some());
        assert!(log.close(limit).failure.is_none());
    }

    #[test]
    fn announcing_a_file_result_in_control_leaves_the_stop_for_the_live_process() {
        with_session(|session| {
            let (_sender, queue) = mpsc::channel();
            let inputs = Inputs::new(&queue, None);
            assert!(session.control_turn(&inputs, &mut |owner| {
                owner.begin_tuning();
                assert!(owner.retire_for_tuning(RestartPurpose::Lock, "test-lock".into()));
                owner.announce(EventBody::TuningReload(NoFacts {}));
            }));
            assert_eq!(
                session.disposition(),
                Disposition::Replacing(RestartPurpose::Lock)
            );
            let mut effects = std::iter::from_fn(|| session.core.next_effect());
            assert!(effects.any(|effect| matches!(effect, Effect::Cameras(CameraOrder::Stop(_)))));
            assert!(effects.any(|effect| matches!(effect, Effect::Log(event, _) if matches!(event.body, EventBody::TuningReload(_)))));
        });
    }

    #[test]
    fn a_preview_fault_takes_precedence_over_a_queued_return_before_stop() {
        use cam_recorder_camera_protocol::{CameraError, CaptureFault};

        let (core, run, log, _root) = crate::tests::preview_for_control_turn();
        let mut session = Session::with_core(core, run, LaunchId::default(), None, &log).unwrap();
        let (_sender, queue) = mpsc::channel();
        let inputs = Inputs::new(&queue, None);
        let fault = CaptureFault::Other(CameraError::failed("sensor preview interrupted"));
        session.core.camera(CameraEvent::Fault(fault), now());
        assert_eq!(session.disposition(), Disposition::Recovering);
        assert!(session.previewing());
        assert!(!session.core.camera_lost());
        assert!(!session.control_turn(&inputs, &mut |_| panic!("queued EndRegionEdit")));
        assert_eq!(session.disposition(), Disposition::Recovering);
        let limit = Duration::from_secs(20);
        assert!(session.files.close(limit).is_some());
        assert!(log.close(limit).failure.is_none());
    }

    #[test]
    fn the_stop_flag_and_then_the_stop_message_each_suppress_controls() {
        with_session(|session| {
            let (sender, queue) = mpsc::channel();
            let pending = Cell::new(true);
            let stopping = || pending.get();
            let mut inputs = Inputs::new(&queue, Some(&stopping));
            assert!(!session.control_turn(&inputs, &mut |_| panic!("pending stop")));
            sender
                .send(Input::Stop(StopRequest {
                    cause: StopCause::CtrlC,
                    detected: cam_recorder_requests::MonotonicNanos::now(),
                }))
                .unwrap();
            inputs.take(&mut session.core, true, now);
            pending.set(false);
            assert_eq!(session.disposition(), Disposition::Stopping);
            assert!(!session.control_turn(&inputs, &mut |_| panic!("already stopping")));
        });
    }

    #[test]
    fn a_control_panic_stops_capture_without_claiming_camera_loss() {
        with_session(|session| {
            let (_sender, queue) = mpsc::channel();
            let inputs = Inputs::new(&queue, None);
            assert!(session.control_turn(&inputs, &mut |_| panic!("control fault")));
            assert_eq!(session.disposition(), Disposition::Stopping);
            assert!(!session.core.camera_lost());
            let mut effects = std::iter::from_fn(|| session.core.next_effect());
            assert!(effects.any(|effect| matches!(effect, Effect::Cameras(CameraOrder::Stop(_)))));
        });
    }
}
