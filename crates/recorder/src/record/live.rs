//! The optional browser follows the same events as the terminal.

use crate::{FinishedSession, RecordError, RecordProblem};
use cam_recorder_camera_protocol::MonotonicNanos;
use cam_recorder_config::{AppliedSession, Settings};
use cam_recorder_events::{
    Capacity, Decision, Event, EventBody, EventId, LifecycleState, PreviewFailure, RecordStatus,
    RejectionReason, SegmentRef, StopReason, Validity,
};
use cam_recorder_images::ImageLease;
use cam_recorder_playback::{Player, Publications, page as player_page};
use cam_recorder_preview::{
    Ending, Generation, Outcome, PreparedChange, Preview, Services, Started, Status,
};
use cam_recorder_requests::Step;
use cam_recorder_session::Disposition;
use std::{
    collections::HashSet,
    num::NonZeroU64,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

const INTERVAL: Duration = Duration::from_millis(250);
const LIMIT: Duration = Duration::from_secs(2);

enum Phase {
    Recording,
    Recovering,
    Stopping(StopReason),
}

/// Only the event for this transition may install a new image geometry.
enum Confirmation {
    Apply(String),
    Preview(serde_json::Map<String, serde_json::Value>),
    Restore(String),
}

pub(super) struct Live {
    started: Option<Started>,
    publications: Option<Publications>,
    generation: Generation,
    // A failed attempt can discard its own proposal but cannot undo a
    // preceding commit that a slow browser has not picked up yet.
    staged: Option<(Confirmation, PreparedChange)>,
    temporary: bool,
    committed: Option<PreparedChange>,
    unlocked: bool,
    status: Status,
    publishing: HashSet<EventId>,
    changed: bool,
    last: Option<Instant>,
    phase: Phase,
    retiring: bool,
    recovery_failed: bool,
    withdrawing: bool,
    failed: bool,
    failure: Option<PreviewFailure>,
}

impl Live {
    pub fn new() -> Self {
        Self {
            started: None,
            publications: None,
            generation: Generation::INITIAL,
            staged: None,
            temporary: false,
            committed: None,
            unlocked: false,
            status: Status {
                state: "arming",
                capacity: Capacity {
                    recording_capacity: NonZeroU64::MIN,
                    outstanding_segments: 0,
                },
                publishing: 0,
                last_decline: None,
                timing: None,
                warnings: Vec::new(),
                omitted_warnings: 0,
            },
            publishing: HashSet::new(),
            changed: false,
            last: None,
            phase: Phase::Recording,
            retiring: false,
            recovery_failed: false,
            withdrawing: false,
            failed: false,
            failure: None,
        }
    }

    pub fn without_controller(&mut self) {
        if let Some(started) = &mut self.started {
            started.preview.without_presentation();
        }
    }

    pub fn start(
        &mut self,
        settings: Settings,
        directory: &Path,
        warning: Option<String>,
        player_enabled: bool,
        events: &mut Vec<EventBody>,
        services: Services,
    ) -> bool {
        if !settings.preview.enabled {
            return false;
        }
        if let Some(message) = warning {
            events.push(EventBody::PreviewFailure(PreviewFailure { message }));
            return false;
        }
        let directory = directory.to_owned();
        let start = move || {
            let (services, publications) = if player_enabled {
                let (player, feed) = Player::embedded();
                let services = services.player(
                    player.collection_id().to_owned(),
                    player_page,
                    move |request| player.answer(request),
                );
                (services, Some(feed))
            } else {
                (services, None)
            };
            let started = Preview::start_with(&settings, &directory, services)?;
            Ok((started, publications))
        };
        let (started, publications) = match bounded("start preview", start) {
            Ok(started) => started,
            Err(failure) => {
                events.push(EventBody::PreviewFailure(failure));
                return false;
            }
        };
        let mut ready = started.preview.ready().clone();
        if let Some(host) = events.iter().find_map(|event| match event {
            EventBody::Startup(start) => Some(&start.machine.node),
            _ => None,
        }) && host.starts_with(|c: char| c.is_ascii_alphanumeric())
            && host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-._".contains(&c))
            && let Some(command) = &mut ready.ssh_forwarding
        {
            *command = command.replace("<camera-host>", host);
        }
        self.changed = false;
        if let Some(message) = started.preview.player_warning() {
            events.push(EventBody::Notice(cam_recorder_events::Notice {
                message: message.into(),
            }));
        } else {
            self.publications = publications;
        }
        self.started = Some(started);
        events.push(EventBody::PreviewReady(ready));
        true
    }

    /// Admission includes the task and descriptor checks during server
    /// startup. Even paused playback can still hold its memory reservation.
    pub fn player_running(&self) -> bool {
        self.publications.is_some()
    }

    // A panic on the recorder's thread must never unwind into the session.
    // Leave the server for bounded shutdown after the last writer.
    fn guard(&mut self, work: impl FnOnce(&mut Self)) {
        if !self.failed && catch_unwind(AssertUnwindSafe(|| work(self))).is_err() {
            self.fail("internal error updating the preview");
        }
    }

    fn fail(&mut self, message: &str) {
        self.failed = true;
        if let Some(feed) = &self.publications {
            feed.pause(true);
        }
        self.staged = None;
        self.committed = None;
        if let Some(started) = &mut self.started {
            self.generation = started.preview.restart();
            started.reporter.fail();
        }
        self.failure = Some(failure(message));
    }

    /// Stage only verified readback, before the candidate starts. Session
    /// checks the snapshot and announces its hash after a proven baseline.
    pub fn prepare_change(&mut self, applied: &AppliedSession) {
        self.stage(applied, || Confirmation::Apply(applied.sha256().to_owned()));
    }

    pub fn prepare_preview(&mut self, applied: &AppliedSession) {
        self.stage(applied, || {
            Confirmation::Preview(
                serde_json::from_str(applied.canonical_json()).expect("canonical session object"),
            )
        });
    }

    pub fn prepare_return(&mut self, applied: &AppliedSession) {
        // A refused Apply has not changed the visible geometry. Only a
        // confirmed sensor preview requires a switch back to recording.
        if self.temporary {
            self.stage(applied, || {
                Confirmation::Restore(applied.sha256().to_owned())
            });
        }
    }

    fn stage(&mut self, applied: &AppliedSession, expected: impl FnOnce() -> Confirmation) {
        self.guard(|live| {
            if let Some(started) = &live.started {
                let change = started.preview.prepare_change(applied.settings());
                live.staged = Some((expected(), change));
            }
        });
    }

    fn install_change(&mut self) {
        if let Some(change) = self.committed.take()
            && let Some(started) = &mut self.started
        {
            match started.preview.try_replace(change) {
                Ok(generation) => self.generation = generation,
                Err(change) => self.committed = Some(change),
            }
        }
    }

    /// Try once, including after a preview failure. Only a true answer
    /// permits the recorder to reclaim the old pool.
    pub fn withdrawn(&mut self) -> bool {
        self.withdrawing = self.started.as_mut().is_some_and(|started| {
            !catch_unwind(AssertUnwindSafe(|| started.feed.withdraw())).unwrap_or(false)
        });
        !self.withdrawing
    }

    pub fn offer(&mut self, images: &ImageLease, finished: MonotonicNanos) {
        self.guard(|live| {
            if !live.withdrawing
                && live.staged.is_none()
                && live.committed.is_none()
                && let Some(started) = &mut live.started
            {
                // Sample Instant first so a pause between clock reads can only age the image.
                let now = Instant::now();
                if let Some(since) = now.checked_sub(MonotonicNanos::now().since(finished)) {
                    started.feed.offer_for(live.generation, images, since);
                }
            }
        });
    }

    pub fn timing(&mut self) -> Option<cam_recorder_events::PreviewTiming> {
        let mut sample = None;
        self.guard(|live| {
            sample = live
                .started
                .as_ref()
                .and_then(|started| started.preview.timing());
        });
        sample
    }

    pub fn observe(&mut self, event: &Event) {
        // The camera and pool warnings precede startup.
        if self.started.is_none() && !matches!(event.body, EventBody::Notice(_)) {
            return;
        }
        self.guard(|live| {
            live.apply(&event.body);
            // A counter report brings the current camera timings about once a
            // second. Reuse it even if the browser skipped most of the images.
            if let EventBody::CameraTiming(timing) = &event.body
                && !live.retiring
                && live.staged.is_none()
                && live.committed.is_none()
            {
                let emitted = MonotonicNanos(event.monotonic_ns.0);
                let at = Instant::now().checked_sub(MonotonicNanos::now().since(emitted));
                live.status.timing = at.map(|at| (live.generation, at, Arc::new(timing.clone())));
                live.changed = true;
            }
            if let Some(feed) = &mut live.publications {
                feed.pause(
                    live.failed
                        || live.retiring
                        || live.status.capacity.outstanding_segments > 0
                        || live.status.publishing > 0
                        || !matches!(live.phase, Phase::Recording),
                );
                feed.observe(event);
            }
        });
    }

    pub fn published(&mut self, path: &Path, metadata: &std::fs::Metadata, segment: &SegmentRef) {
        self.guard(|live| {
            if let Some(feed) = &mut live.publications {
                feed.published(path, metadata, segment);
            }
        });
    }

    fn apply(&mut self, event: &EventBody) {
        if matches!(
            event,
            EventBody::ConfigurationApplied(_) | EventBody::TuningRoiContext(_)
        ) || (self.temporary && matches!(event, EventBody::Startup(_)))
        {
            let Some((expected, prepared)) = self.staged.take() else {
                self.fail("the applied settings differ from the prepared preview");
                return;
            };
            self.temporary = match (expected, event) {
                (Confirmation::Preview(config), EventBody::TuningRoiContext(context))
                    if config == context.temporary_configuration =>
                {
                    true
                }
                (Confirmation::Apply(hash), EventBody::ConfigurationApplied(change))
                    if hash == change.configuration_sha256 =>
                {
                    false
                }
                (Confirmation::Restore(hash), EventBody::Startup(start))
                    if hash == start.configuration_sha256 =>
                {
                    false
                }
                _ => {
                    self.fail("the applied settings differ from the prepared preview");
                    return;
                }
            };
            self.committed = Some(prepared);
            self.install_change();
        }
        let status = &mut self.status;
        match event {
            EventBody::Startup(start) => {
                status.capacity = start.capacity;
                // Apply, Restore and Lock announce startup only after a
                // confirmed baseline. Recovery waits for RecoveryComplete.
                if self.unlocked && matches!(self.phase, Phase::Recording) {
                    self.retiring = false;
                }
            }
            EventBody::Lifecycle(change) => {
                status.state = match change.state {
                    LifecycleState::Arming | LifecycleState::Armed if self.unlocked => "tuning",
                    LifecycleState::Arming => "arming",
                    LifecycleState::Armed => "armed",
                    LifecycleState::CapturingPost => "recording",
                    LifecycleState::TuningDraining => {
                        self.unlocked = true;
                        "draining for tuning"
                    }
                    LifecycleState::WriterBusy => "writer busy",
                    LifecycleState::FrameTriggersStopped => "frame triggers stopped",
                    LifecycleState::FrameTriggerStopFailed => "frame trigger stop failed",
                    _ => return,
                };
            }
            EventBody::Request(request) => {
                status.capacity = request.capacity;
                status.last_decline = match &request.decision {
                    Decision::Accepted { .. } => None,
                    Decision::Rejected {
                        reason: RejectionReason::WriterBusy,
                        ..
                    } => {
                        let Capacity {
                            outstanding_segments,
                            recording_capacity,
                        } = request.capacity;
                        Some(format!(
                            "writer busy ({outstanding_segments}/{recording_capacity} in flight at refusal)"
                        ))
                    }
                    Decision::Rejected { reason, .. } => {
                        Some(reason.as_str().replace(['_', '-'], " "))
                    }
                };
            }
            EventBody::CapacityReleased(released) => status.capacity = released.capacity,
            // One recording can have both notices. Only outstanding
            // recordings hold slots, even across acquisition changes.
            EventBody::WriterStart(start) => {
                self.publishing.insert(start.segment.event_id.clone());
            }
            EventBody::SegmentIncompleteQueued(queued) => {
                self.publishing.insert(queued.segment.event_id.clone());
            }
            EventBody::WriterComplete(written) => {
                self.publishing.remove(&written.segment.event_id);
                if let Validity::Invalid { cause } = &written.validity {
                    status.warn(cause, event.name());
                }
            }
            EventBody::WriterFailure(failure) => {
                self.publishing.remove(&failure.segment.event_id);
                status.warn(&failure.error, event.name());
            }
            EventBody::SegmentIncomplete(incomplete) => {
                self.publishing.remove(&incomplete.segment.event_id);
                status.warn(&incomplete.failure_cause, event.name());
            }
            EventBody::ShutdownRequested(request) => {
                self.staged = None;
                self.phase = Phase::Stopping(request.reason.clone());
            }
            EventBody::AcquisitionStopped(_) => status.state = "acquisition stopped",
            // A fault stops this acquisition. The recording session can continue.
            EventBody::RecoveryStarted(_) => {
                self.staged = None;
                self.phase = Phase::Recovering;
            }
            EventBody::TuningRoiContext(_) => {
                self.retiring = false;
                self.unlocked = true;
                status.state = "tuning";
            }
            EventBody::TuningUnlocked(_) | EventBody::ConfigurationApplied(_) => {
                self.unlocked = true;
                status.state = "tuning";
            }
            EventBody::TuningLocked(locked) => {
                self.unlocked = false;
                status.capacity = locked.capacity;
                status.state = "arming";
            }
            EventBody::TuningOperationFailed(failed)
                if matches!(failed.action.as_str(), "apply" | "restore" | "roi-context") =>
            {
                self.staged = None;
                status.state = "tuning";
            }
            EventBody::RecoveryRestarting(_) | EventBody::TuningRestarting(_) => {
                self.retiring = true;
                status.timing = None;
                self.staged = None;
                if matches!(event, EventBody::RecoveryRestarting(_)) {
                    self.phase = Phase::Recovering;
                } else {
                    self.unlocked = true;
                    status.state = "tuning";
                }
                // Once per new acquisition, even if opening it takes several tries.
                if let Some(started) = &mut self.started {
                    self.generation = started.preview.restart();
                }
            }
            EventBody::RecoveryComplete(complete) => {
                self.phase = Phase::Recording;
                self.retiring = false;
                status.capacity.outstanding_segments = complete.outstanding_segments;
                status.state = if self.unlocked || !complete.trigger_gate_open {
                    "tuning"
                } else if complete.trigger_eligible {
                    "armed"
                } else {
                    "writer busy"
                };
            }
            EventBody::RecoveryCancelled(cancelled) => {
                self.phase = Phase::Stopping(cancelled.reason.clone());
            }
            EventBody::RecoveryFailed(failure) => {
                self.recovery_failed = true;
                self.phase = Phase::Stopping(StopReason::IntegrityFault);
                status.warn(&failure.message, event.name());
            }
            EventBody::Notice(notice) => status.warn(&notice.message, event.name()),
            EventBody::IntegrityFault(fault) => status.warn(&fault.fault.reason, event.name()),
            EventBody::Failure(failure) => status.warn(&failure.message, event.name()),
            EventBody::CleanupFailure(failure) => status.warn(&failure.message, event.name()),
            _ => return,
        }
        status.publishing = self.publishing.len() as u64;
        status.state = match self.phase {
            Phase::Recording => status.state,
            Phase::Recovering => "recovering",
            Phase::Stopping(_) if status.publishing > 0 => "saving",
            Phase::Stopping(StopReason::TerminalClosed) => "terminal closed",
            Phase::Stopping(_) => "stopping",
        };
        self.changed = true;
        if matches!(
            event,
            EventBody::ShutdownRequested(_)
                | EventBody::TuningUnlocked(_)
                | EventBody::ConfigurationApplied(_)
                | EventBody::TuningRoiContext(_)
                | EventBody::TuningRestarting(_)
                | EventBody::Lifecycle(cam_recorder_events::Lifecycle {
                    state: LifecycleState::TuningDraining,
                    ..
                })
                | EventBody::RecoveryStarted(_)
                | EventBody::RecoveryCancelled(_)
                | EventBody::RecoveryFailed(_)
        ) {
            self.report();
        }
    }

    fn report(&mut self) {
        if let Some(started) = &mut self.started {
            started.reporter.report(self.status.clone());
            self.last = Some(Instant::now());
            self.changed = false;
        }
    }

    /// The next turn can be a long time away. A lost camera process might not
    /// have supplied a shutdown event at all.
    pub fn retiring(&mut self, disposition: Disposition) {
        self.staged = None;
        self.withdrawn();
        self.guard(|live| {
            if let Some(feed) = &live.publications {
                feed.pause(true);
            }
            live.retiring = true;
            live.status.timing = None;
            live.status.state = match disposition {
                Disposition::Recovering => "recovering",
                Disposition::Replacing(_) => "tuning",
                _ if live.status.publishing > 0 => "saving",
                _ if matches!(live.phase, Phase::Stopping(StopReason::TerminalClosed)) => {
                    "terminal closed"
                }
                _ => "stopping",
            };
            live.report();
        });
    }

    pub fn update(&mut self) -> Option<PreviewFailure> {
        if self.withdrawing {
            self.withdrawn();
        }
        self.guard(|live| {
            live.install_change();
            if live.changed && live.last.is_none_or(|last| last.elapsed() >= INTERVAL) {
                live.report();
            }
            if let Some(started) = &mut live.started {
                live.failure = started.feed.take_failure();
            }
        });
        self.failure.take()
    }

    pub fn stop(
        mut self,
        terminal: &RecordStatus,
        result: &Result<FinishedSession, RecordError>,
    ) -> Option<PreviewFailure> {
        let Started {
            preview,
            mut feed,
            mut reporter,
        } = self.started.take()?;
        let outcome = self.outcome(terminal, result);
        let status = self.status;
        let returned = feed.withdraw();
        let stopped = bounded("stop preview", move || {
            if !self.failed {
                reporter.report(status);
            }
            Ok(preview.stop(Some(outcome)))
        });
        // A lease keeps its mapping alive even if the worker never comes back.
        let free = returned || feed.withdraw();
        let mut problems = Vec::new();
        if let Some(problem) = self.failure.take().or_else(|| feed.take_failure()) {
            problems.push(problem.message);
        }
        match stopped {
            Err(problem) => problems.push(problem.message),
            Ok(false) => problems.push("preview did not stop in time".into()),
            Ok(true) => {}
        }
        if !free {
            problems.push("preview still borrowing an image group".into());
        }
        (!problems.is_empty()).then(|| PreviewFailure {
            message: problems.join("; "),
        })
    }

    fn outcome(
        &self,
        terminal: &RecordStatus,
        result: &Result<FinishedSession, RecordError>,
    ) -> Outcome {
        let ending = match result {
            Ok(session) => match terminal
                .proven_summary(session.run_directory.as_deref(), &session.recordings)
            {
                Ok(summary) => {
                    let ending = match self.phase {
                        Phase::Stopping(StopReason::CtrlC) => Ending::StoppedByOperator,
                        Phase::Stopping(StopReason::TerminalClosed) => Ending::TerminalClosed,
                        _ => Ending::Stopped,
                    };
                    return Outcome { ending, summary };
                }
                Err((_, reason)) => Ending::RecordingFailed(reason),
            },
            Err(error) => {
                let cause = error.reason.clone();
                match error.problem {
                    RecordProblem::Acquisition if self.recovery_failed => {
                        Ending::RecoveryFailed(cause)
                    }
                    RecordProblem::Acquisition => Ending::AcquisitionFailed(cause),
                    RecordProblem::Hardware | RecordProblem::HardwareFault => {
                        Ending::HardwareFailure(cause)
                    }
                    RecordProblem::Publication => Ending::PublicationFailed(cause),
                    RecordProblem::Interrupted if cause.is_empty() => Ending::Stopped,
                    _ => Ending::RecordingFailed(cause),
                }
            }
        };
        Outcome {
            ending,
            summary: terminal.counts_so_far().0,
        }
    }
}

fn failure(message: &str) -> PreviewFailure {
    PreviewFailure {
        message: format!("preview: {message}"),
    }
}

/// Even a stalled listener or a panic during startup or shutdown is local to Live.
fn bounded<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> Result<T, PreviewFailure> + Send + 'static,
) -> Result<T, PreviewFailure> {
    let step = Step::start(name, work).map_err(|error| failure(&format!("{name}: {error}")))?;
    catch_unwind(AssertUnwindSafe(|| step.within(LIMIT)))
        .map_err(|_| failure(&format!("internal error during {name}")))?
        .ok_or_else(|| failure(&format!("timeout during {name}")))?
}

#[cfg(test)]
#[path = "../../../preview/tests/live/page.rs"]
#[allow(dead_code, reason = "the other requests are used by preview tests")]
mod page;

#[cfg(test)]
mod tests {
    use super::*;
    use cam_recorder_events::{
        LogReader, SegmentIncompleteQueued, SegmentRef, ShutdownRequested, StatusStream,
        WriterFailure, WriterStart,
    };

    fn watching() -> (Live, page::Page) {
        let mut live = Live::new();
        let data = include_bytes!("../../../session-file/tests/data/session.toml");
        let session = cam_recorder_config::DeclaredSession::parse(data).unwrap();
        let mut settings = session.settings().clone();
        settings.preview.port = 0;
        settings.preview.enabled = true;
        let mut events = Vec::new();
        let directory = tempfile::tempdir().unwrap();
        live.start(
            settings,
            directory.path(),
            None,
            false,
            &mut events,
            Default::default(),
        );
        let [EventBody::PreviewReady(ready)] = events.as_slice() else {
            panic!("preview unavailable: {events:?}")
        };
        let address: std::net::SocketAddr = ready
            .url
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .parse()
            .unwrap();
        (live, page::Page::new(address.port(), "watch"))
    }

    #[test]
    fn panics_are_reported_once_and_leave_the_session_running() {
        let error = bounded::<()>("start preview", || panic!("test")).unwrap_err();
        assert!(error.message.contains("start preview"));
        let (mut live, mut page) = watching();
        live.status.state = "armed";
        live.changed = true;
        assert!(live.update().is_none());
        page.ask();
        assert_eq!(page.state["status"]["state"], "armed");
        live.guard(|_| panic!("test"));
        assert!(live.update().unwrap().message.contains("internal error"));
        live.guard(|_| panic!("should not run"));
        assert!(live.update().is_none());
        page.ask();
        assert_eq!(page.state["failure"], "Preview stopped updating");
        assert!(page.state["status"].is_null());
        assert_eq!(page.state["is_over"], false);
    }

    fn event(name: &str) -> Event {
        let events = include_bytes!("../../../events/tests/session.jsonl");
        LogReader::new(&events[..])
            .map(|entry| entry.content.unwrap().into_event().unwrap())
            .find(|event| event.body.name() == name)
            .unwrap()
    }

    #[test]
    fn camera_timing_follows_the_hardware_and_expires_on_restart() {
        let (mut live, mut page) = watching();
        page.ask();
        let mut sample = event("camera-timing");
        let EventBody::CameraTiming(timing) = &mut sample.body else {
            unreachable!()
        };
        // The first camera has only receipt times. The fourth slot has no
        // report, even though its identity sorts before the other two.
        let mut left = timing.cameras["SYN-LEFT"].clone();
        left.receive_rate_hz = Some(96.0);
        left.observed_rate_hz = None;
        timing.cameras.insert("cam-left".into(), left);
        let right = timing.cameras["SYN-RIGHT"].clone();
        timing.cameras.insert("cam-right".into(), right);
        sample.monotonic_ns.0 = MonotonicNanos::now().0;
        live.observe(&sample);
        live.report();
        page.ask();
        let cameras = &page.state["cameras"];
        assert_eq!(cameras[0]["timing"]["receive_rate_hz"], 96.0);
        assert!(cameras[0]["timing"]["observed_rate_hz"].is_null());
        assert!(cameras[0]["timing"]["interval_stddev_ns"].is_null());
        assert_eq!(cameras[1]["timing"]["observed_rate_hz"], 99.75);
        assert_eq!(cameras[1]["timing"]["clock_source"], "sdk-dma-transfer");
        assert_eq!(cameras[1]["timing"]["interval_stddev_ns"], 812.5);
        assert!(cameras[2].get("timing").is_none());
        assert!(!page.state.to_string().contains("SYN-"));
        assert!(!page.state.to_string().contains("observed_frames"));

        // A restart can reach a page before the status of the new acquisition.
        live.started.as_mut().unwrap().preview.restart();
        page.ask();
        assert!(page.state["cameras"][1].get("timing").is_none());
        live.retiring(Disposition::Recovering);
        live.observe(&sample);
        assert!(live.status.timing.is_none());
    }

    fn candidate() -> AppliedSession {
        geometry("320, 240")
    }

    fn geometry(size: &str) -> AppliedSession {
        use cam_recorder_config::{CameraReadback, DeclaredSession, Readback};
        let data = include_str!("../../../session-file/tests/data/session.toml");
        let text = data.replace("800, 600", size);
        let session = DeclaredSession::parse(text.as_bytes())
            .unwrap()
            .with_directory(Path::new("/recordings"))
            .unwrap();
        let settings = session.settings();
        let cameras = settings.cameras.values().map(|camera| {
            (
                camera.hardware_id.clone(),
                CameraReadback {
                    settings: camera.settings.clone(),
                    pixel_format: settings.pixel_format,
                },
            )
        });
        session
            .applied(&Readback {
                frame_rate_hz: settings.hardware.frame_rate_hz,
                pulse_width_us: settings.hardware.pulse_width_us,
                cameras: cameras.collect(),
            })
            .unwrap()
    }

    fn installed(live: &mut Live) {
        let started = Instant::now();
        while live.committed.is_some() {
            assert!(started.elapsed() < LIMIT);
            assert!(live.update().is_none());
            std::thread::yield_now();
        }
    }

    #[test]
    fn a_temporary_sensor_view_ends_only_on_the_matching_startup() {
        let (mut live, mut page) = watching();
        page.ask();
        let recording = geometry("800, 600");
        let preview = candidate();
        live.observe(&event("tuning-unlocked"));
        live.prepare_preview(&preview);
        live.observe(&Event {
            body: EventBody::TuningRoiContext(cam_recorder_events::TuningRoiContext {
                camera_id: "camera".into(),
                temporary_configuration: serde_json::from_str(preview.canonical_json()).unwrap(),
            }),
            ..event("configuration-applied")
        });
        installed(&mut live);
        page.ask();
        assert_eq!(page.state["cameras"][0]["width"], 320);
        assert!(live.temporary);
        let generation = page.state["generation"].clone();
        live.retiring(Disposition::Recovering);
        live.prepare_return(&recording);
        page.ask();
        assert_eq!(page.state["generation"], generation);
        let mut restored = event("startup");
        let EventBody::Startup(startup) = &mut restored.body else {
            unreachable!()
        };
        startup.configuration_sha256 = recording.sha256().to_owned();
        live.observe(&restored);
        installed(&mut live);
        page.ask();
        assert_ne!(page.state["generation"], generation);
        assert_eq!(page.state["cameras"][0]["width"], 800);
        assert!(!live.temporary);
        assert!(!live.failed);
    }

    #[test]
    fn only_a_confirmed_candidate_changes_the_camera_descriptions() {
        let (mut live, mut page) = watching();
        page.ask();
        let initial = page.state["generation"].clone();
        let proposed = candidate();
        live.observe(&event("tuning-unlocked"));
        live.prepare_change(&proposed);
        page.ask();
        assert_eq!(page.state["generation"], initial);
        assert_eq!(page.state["cameras"][0]["width"], 800);

        live.observe(&event("tuning-operation-failed"));
        assert!(live.staged.is_none());
        live.prepare_change(&proposed);
        live.retiring(Disposition::Replacing(
            cam_recorder_session::RestartPurpose::Restore,
        ));
        assert!(live.staged.is_none());
        assert!(live.withdrawn());
        page.ask();
        assert_eq!(page.state["cameras"][0]["width"], 800);

        live.prepare_change(&proposed);
        let document: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(proposed.canonical_json()).unwrap();
        live.observe(&Event {
            body: EventBody::ConfigurationApplied(cam_recorder_events::ConfigurationApplied {
                configuration_sha256: proposed.sha256().into(),
                resolved_configuration: document.clone(),
                requested_configuration: document,
                snapshot: "/recordings/effective-session-0001.toml".into(),
            }),
            ..event("configuration-applied")
        });
        installed(&mut live);
        page.ask();
        assert_ne!(page.state["generation"], initial);
        assert_eq!(page.state["cameras"][0]["width"], 320);
        assert_eq!(page.state["cameras"][0]["height"], 240);
        assert_eq!(page.state["status"]["state"], "tuning");

        // A later mismatched commit must not reuse the previous geometry.
        live.prepare_change(&proposed);
        live.observe(&event("configuration-applied"));
        assert!(live.update().unwrap().message.contains("applied settings"));
        assert!(live.failed);
        assert!(live.withdrawn());
    }

    #[test]
    fn recovery_cannot_arm_an_unlocked_session() {
        use cam_recorder_events::{Lifecycle, RequestGate};
        let mut live = Live::new();
        live.apply(&event("tuning-unlocked").body);
        live.apply(&event("recovery-started").body);
        live.apply(&event("recovery-complete").body);
        assert_eq!(live.status.state, "tuning");
        let armed = EventBody::Lifecycle(Lifecycle {
            state: LifecycleState::Armed,
            request_gate: Some(RequestGate::Open),
        });
        live.apply(&armed);
        assert_eq!(live.status.state, "tuning");
        live.apply(&event("tuning-locked").body);
        live.apply(&armed);
        assert_eq!(live.status.state, "armed");
    }

    #[test]
    fn closing_admission_for_tuning_clears_the_armed_status() {
        use cam_recorder_events::{Lifecycle, RequestGate, TuningUnlocked};
        let mut live = Live::new();
        live.status.state = "armed";
        live.apply(&EventBody::Lifecycle(Lifecycle {
            state: LifecycleState::TuningDraining,
            request_gate: Some(RequestGate::Closed),
        }));
        assert_eq!(live.status.state, "draining for tuning");
        live.apply(&EventBody::TuningUnlocked(TuningUnlocked {
            explicit_restarts: true,
        }));
        assert_eq!(live.status.state, "tuning");
    }

    #[test]
    fn retiring_an_acquisition_does_not_pin_the_page_to_stopping() {
        let mut live = Live::new();
        let events = include_bytes!("../../../events/tests/session.jsonl");
        let mut retired = false;
        for entry in LogReader::new(&events[..]) {
            let event = entry.content.unwrap().into_event().unwrap();
            live.apply(&event.body);
            match event.body {
                EventBody::AcquisitionStopped(_) => {
                    retired = true;
                    assert_eq!(live.status.state, "recovering");
                }
                EventBody::RecoveryComplete(complete) => {
                    assert!(retired);
                    assert_eq!(
                        live.status.capacity.outstanding_segments,
                        complete.outstanding_segments
                    );
                    assert_eq!(live.status.state, "armed");
                }
                EventBody::Lifecycle(change)
                    if retired && change.state == LifecycleState::Armed =>
                {
                    assert_eq!(live.status.state, "armed");
                    break;
                }
                _ => {}
            }
        }
        assert!(retired);
        live.apply(&EventBody::ShutdownRequested(ShutdownRequested {
            reason: StopReason::TerminalClosed,
        }));
        assert_eq!(live.status.state, "terminal closed");
    }

    fn start_writer(live: &mut Live, path: &str) -> SegmentRef {
        let segment = SegmentRef {
            event_id: EventId::new(path).unwrap(),
            capture_acquisition_index: NonZeroU64::MIN,
            configuration_revision: 0,
        };
        live.apply(&EventBody::WriterStart(WriterStart {
            segment: segment.clone(),
            path: path.into(),
            outstanding_segments: live.status.publishing + 1,
        }));
        segment
    }

    #[test]
    fn one_failed_writer_does_not_hide_another_save() {
        let mut live = Live::new();
        live.status.capacity.recording_capacity = NonZeroU64::new(2).unwrap();
        let first = start_writer(&mut live, "/data/first.h5");
        let second = start_writer(&mut live, "/data/second.h5");
        live.apply(&EventBody::SegmentIncompleteQueued(
            SegmentIncompleteQueued {
                segment: second.clone(),
                path: "/data/second.incomplete.h5".into(),
            },
        ));
        assert_eq!(live.status.publishing, 2);
        live.apply(&EventBody::ShutdownRequested(ShutdownRequested {
            reason: StopReason::TerminalClosed,
        }));
        let failed = |segment| {
            EventBody::WriterFailure(WriterFailure {
                segment,
                error: "disk full".into(),
            })
        };
        live.apply(&failed(first));
        assert_eq!(live.status.publishing, 1);
        assert_eq!(live.status.state, "saving");
        live.apply(&failed(second));
        assert_eq!(live.status.publishing, 0);
        assert_eq!(live.status.state, "terminal closed");
    }

    #[test]
    fn the_page_follows_the_log_through_refusal_publication_and_a_fault() {
        let mut live = Live::new();
        let events = include_bytes!("../../../events/tests/session.jsonl");
        let mut refusals = 0;
        for entry in LogReader::new(&events[..]) {
            let event = entry.content.unwrap().into_event().unwrap();
            live.apply(&event.body);
            match event.body {
                EventBody::Request(request) => {
                    let expected = match request.decision {
                        Decision::Accepted { .. } => None,
                        Decision::Rejected {
                            reason: RejectionReason::CapturingPost,
                            ..
                        } => Some("capturing post"),
                        Decision::Rejected {
                            reason: RejectionReason::FilenameUnavailable,
                            ..
                        } => Some("recording filename unavailable"),
                        other => panic!("unexpected decision {other:?}"),
                    };
                    assert_eq!(live.status.last_decline.as_deref(), expected);
                    refusals += usize::from(expected.is_some());
                    assert_eq!(live.status.capacity, request.capacity);
                }
                EventBody::WriterStart(_) => assert_eq!(live.status.publishing, 1),
                EventBody::CapacityReleased(_) => assert_eq!(live.status.publishing, 0),
                EventBody::IntegrityFault(_) => break,
                _ => {}
            }
        }
        assert_eq!(refusals, 2);
        assert!(!live.status.warnings.is_empty());
        start_writer(&mut live, "/data/last.h5");
        live.apply(&EventBody::ShutdownRequested(ShutdownRequested {
            reason: StopReason::IntegrityFault,
        }));
        assert_eq!(live.status.state, "saving");
        let terminal = RecordStatus::json(StatusStream::disabled(), StatusStream::disabled());
        let result = Err(RecordError::new(RecordProblem::Acquisition, "lost image"));
        assert!(matches!(
            live.outcome(&terminal, &result).ending,
            Ending::AcquisitionFailed(_)
        ));
    }
}
