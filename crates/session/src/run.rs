//! The loop around the state of a session.

use std::{
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::mpsc::{self, Receiver, Sender, TryRecvError},
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::MonotonicNanos;
use cam_recorder_camera_supervisor::{CameraProcess, CleanUpEnd, End, Outputs};
use cam_recorder_events::{
    AcknowledgementOutput, ErrorType, Event, EventBody, HostNanos, SessionLog,
};
use cam_recorder_images::{ImageLease, ImagePool};
use cam_recorder_output::RunDirectory;
use cam_recorder_requests::{Input, StopSignals};

use crate::{
    core::{CameraOrder, Closed, Core, Effect, Outcome, Problem},
    files::{Files, FilesAnswer, FilesOrder},
    plan::{Plan, PlanError},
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

    /// The delivered images of a validated group. At most one group may be borrowed.
    /// `finished` is when the camera process completed the copy, before delivery.
    fn offer(&mut self, _images: &ImageLease, _finished: MonotonicNanos) {}

    /// Update the display even in the absence of events. Its failure is only a warning.
    fn update(&mut self) -> Option<cam_recorder_events::PreviewFailure> {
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
    sink: S,
    files: Files,
    writers: Writers,
    work: Receiver<Work>,
    limits: crate::Limits,
    has_log_failed: bool,
}

/// What is left of the cameras once they are closed.
#[derive(Debug)]
pub struct Ended {
    /// The pool is in it if the camera process can no longer write to it.
    pub process: End,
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
        plan.revision.check_names(process.requested_cameras())?;
        let (sender, work) = mpsc::channel();
        let answer = |sender: &Sender<Work>| sender.clone();
        let files = answer(&sender);
        let files = Files::start(run, move |answer| {
            // Without a session nobody needs the answer.
            let _ = files.send(Work::Files(answer));
        });
        let workers = plan.revision.settings().recording.writer_workers;
        let writers = Writers::start(workers, move |number, answer| {
            let _ = sender.send(Work::Writer(number, answer));
        });
        let pool_bytes = process.pool().map_or(0, ImagePool::bytes);
        Ok(Self {
            limits: plan.limits.clone(),
            core: Core::new(plan, pool_bytes, process.id(), now())?,
            sink,
            files: files.map_err(PlanError::Thread)?,
            writers: writers.map_err(PlanError::Thread)?,
            work,
            has_log_failed: false,
        })
    }

    /// For starting optional services after the recording workers are ready.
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
        self.capture_using(process, Inputs::new(inputs, None))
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
        )
    }

    fn capture_using(&mut self, mut process: CameraProcess<'_>, mut inputs: Inputs<'_>) -> Ended {
        let run = AssertUnwindSafe(|| self.run(&mut process, &mut inputs));
        if let Err(panic) = catch_unwind(run) {
            let reason = format!("internal error: {}", message(&*panic));
            self.core.camera_failed(&reason, now());
        }
        let mut end = process.finish();
        for event in end.events.drain(..) {
            self.core.camera(event, now());
            self.perform(None);
        }
        if let Some(failure) = &end.failure {
            self.core.camera_failed(&failure.to_string(), now());
        }
        self.perform(None);
        Ended { process: end }
    }

    fn run(&mut self, process: &mut CameraProcess<'_>, inputs: &mut Inputs<'_>) {
        // A stop that came during the start counts.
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
            let next = process.next(Instant::now() + turn);
            let cameras_idle = matches!(next, Ok(None));
            match next {
                Ok(Some(event)) => {
                    if let cam_recorder_camera_supervisor::Event::Group(group) = &event {
                        self.sink.offer(&group.images, group.finished);
                    }
                    self.core.camera(event, now());
                }
                Ok(None) => {}
                Err(failure) => self.core.camera_failed(&failure.to_string(), now()),
            }
            self.perform(Some(process));
            can_wait = inputs.take(&mut self.core, cameras_idle, now) && cameras_idle;
            self.take_answers();
            self.perform(Some(process));
        }
    }

    fn take_answers(&mut self) {
        while let Ok(answer) = self.work.try_recv() {
            self.take_answer(answer);
        }
    }

    fn take_answer(&mut self, answer: Work) {
        match answer {
            Work::Files(answer) => self.core.files(answer, now()),
            Work::Writer(number, answer) => self.core.writer(number, answer, now()),
        }
    }

    /// Does what the session wants to have done, in this order.
    fn perform(&mut self, process: Option<&mut CameraProcess<'_>>) {
        if let Some(failure) = self.sink.update() {
            self.core
                .announce(EventBody::PreviewFailure(failure), now());
        }
        self.perform_effects(process);
    }

    fn perform_effects(&mut self, mut process: Option<&mut CameraProcess<'_>>) {
        while let Some(effect) = self.core.next_effect() {
            match effect {
                Effect::Log(event) => {
                    self.sink.append(&event);
                    if !self.has_log_failed
                        && let Some(reason) = self.sink.failure()
                    {
                        self.has_log_failed = true;
                        self.core.log_failed(&reason, now());
                    }
                }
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

    /// Waits for the recordings that are still being written, and ends the log.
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
        self.core.cameras_closed(closed(ended, clean_up), now());
        self.perform(None);
        let cancelled = self.wait_for_writers(stop_waiting);
        self.check_location();
        self.core.finish(now(), cancelled);
        // No more events can be announced after shutdown-complete.
        self.perform_effects(None);
        // Threads that still write have to see that nobody permits anything any more.
        drop(self.writers);
        let run = self.files.close(self.limits.files);
        Report {
            // The last events may have been the first ones that nobody could write.
            outcome: self.core.outcome(),
            run,
        }
    }

    fn wait_for_writers(&mut self, mut stop_waiting: impl FnMut(&mut S, usize) -> bool) -> bool {
        let mut progress = Instant::now();
        self.take_answers();
        self.perform(None);
        while !self.core.is_drained() {
            if stop_waiting(&mut self.sink, self.core.saving()) {
                return true;
            }
            let bytes = self.core.unwritten_bytes();
            let own = Duration::from_secs(bytes / self.limits.written_bytes_per_second.max(1));
            let Some(rest) = (self.limits.writers + own).checked_sub(progress.elapsed()) else {
                break;
            };
            match self.work.recv_timeout(rest.min(MONITOR)) {
                Ok(answer) => {
                    progress = Instant::now();
                    self.take_answer(answer);
                }
                Err(_) => {
                    // This also frees slots whose images were in use for a moment longer.
                    self.core.caught_up(now(), true);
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
        let deadline = Instant::now() + self.limits.files;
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
                    Err(TryRecvError::Empty) => self.stopping.is_none_or(|stop| !stop()),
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

/// What is known about the outputs.
fn closed(ended: &Ended, clean_up: Option<&CleanUpEnd>) -> Closed {
    let is_safe = match ended.process.outputs {
        Outputs::Safe => true,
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
