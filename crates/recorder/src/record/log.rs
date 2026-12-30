//! One order for the session log and the status, including failures during startup.

use super::{
    connected::{Result, resources, unsafe_outputs},
    live::Live,
};
use crate::{RecordError, RecordProblem};
use cam_recorder_camera_protocol::{CameraError, ExitReason, MonotonicNanos, ReleaseReport};
use cam_recorder_camera_supervisor::{End, Exit, Output, Outputs, StartError};
use cam_recorder_events::{
    AcknowledgementOutput, CleanupFailure, CleanupStage, ErrorType, Event, EventBody, Failure,
    HostNanos, LifecycleState, LogStorage, Notice, RecordStatus, SegmentRef, SessionFailure,
    SessionLog, ShutdownComplete, StopReason,
};
use cam_recorder_output::{Removal, RunDirectory};
use cam_recorder_requests::{KeyboardStatus, Step};
use cam_recorder_session::EventSink;
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    fs::{File, Metadata},
    io,
    num::NonZeroU64,
    path::Path,
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender},
    },
    time::Duration,
};

const CLOSE: Duration = Duration::from_secs(3);

/// Safe outputs and a successful release are separate facts.
pub(super) fn release_failure(report: &ReleaseReport) -> Option<EventBody> {
    let error = report.released.as_ref().err()?;
    Some(EventBody::CleanupFailure(CleanupFailure {
        stage: CleanupStage::HardwareClose,
        error_type: ErrorType::Hardware,
        message: error.to_string(),
    }))
}

/// Keep the process's own evidence distinct from a later cleanup, which
/// can establish safe outputs but cannot make the original close succeed.
pub(super) fn close_failure(report: &ReleaseReport) -> Option<EventBody> {
    if report.outputs_are_safe() {
        return release_failure(report);
    }
    // A single driver failure can prevent all three confirmations.
    let mut failures: Vec<(&CameraError, String)> = Vec::new();
    for (result, step) in [
        (
            &report.triggers_stopped,
            "the Frame Trigger (Front GPO0) stopped",
        ),
        (
            &report.acknowledgement_low,
            "the acknowledgement (Front GPO1) was low",
        ),
        (&report.released, "camera release completed"),
    ] {
        let Err(error) = result else { continue };
        if let Some((_, steps)) = failures.iter_mut().find(|(cause, _)| *cause == error) {
            steps.push_str(" and ");
            steps.push_str(step);
        } else {
            failures.push((error, step.into()));
        }
    }
    let reasons = failures
        .into_iter()
        .map(|(error, steps)| {
            format!("The camera process could not confirm that {steps} ({error})")
        })
        .collect::<Vec<_>>()
        .join(". ");
    Some(unsafe_outputs(reasons))
}

#[test]
fn the_original_close_reports_only_failed_steps_and_each_cause_once() {
    let mut report = ReleaseReport {
        triggers_stopped: Ok(()),
        acknowledgement_low: Err(CameraError::failed("switch failed")),
        released: Ok(()),
    };
    let message = |report: &ReleaseReport| {
        let Some(EventBody::CleanupFailure(failure)) = close_failure(report) else {
            panic!("missing camera close failure");
        };
        assert_eq!(failure.stage, CleanupStage::HardwareClose);
        assert_eq!(failure.error_type, ErrorType::Hardware);
        failure.message
    };
    let acknowledgement = message(&report);
    assert!(acknowledgement.contains("Front GPO1"));
    assert!(acknowledgement.contains("switch failed"));
    assert!(!acknowledgement.contains("Front GPO0"));
    assert!(!acknowledgement.contains("camera release"));

    report.triggers_stopped = Err(CameraError::failed("pulse error"));
    report.released = report.acknowledgement_low.clone();
    let combined = message(&report);
    for expected in [
        "Front GPO0",
        "Front GPO1",
        "camera release",
        "pulse error",
        "switch failed",
    ] {
        assert_eq!(combined.matches(expected).count(), 1, "{combined}");
    }
    report.triggers_stopped = Ok(());
    report.acknowledgement_low = Ok(());
    assert_eq!(message(&report), "switch failed");
    report.released = Ok(());
    assert!(close_failure(&report).is_none());
}

#[test]
fn a_cleanup_can_fail_release_even_after_stopping_both_outputs() {
    let report = ReleaseReport {
        triggers_stopped: Ok(()),
        acknowledgement_low: Ok(()),
        released: Err(cam_recorder_camera_protocol::CameraError::failed(
            "release failed",
        )),
    };
    assert!(report.outputs_are_safe());
    let Some(EventBody::CleanupFailure(event)) = release_failure(&report) else {
        panic!("missing release failure");
    };
    assert_eq!(event.stage, CleanupStage::HardwareClose);
    assert_eq!(event.message, "release failed");
}

/// Hash the actual writes on the log thread. Reopening the path could make
/// somebody else's changes look like part of the log.
struct Hashed {
    file: File,
    hash: Sha256,
    saved: Sender<[u8; 32]>,
}

impl LogStorage for Hashed {
    fn append(&mut self, line: &[u8]) -> io::Result<()> {
        self.file.append(line)?;
        self.hash.update(line);
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        self.file.sync()?;
        let _ = self.saved.send(self.hash.finalize_reset().into());
        Ok(())
    }
}

pub(super) struct Log<'a> {
    pub status: &'a mut RecordStatus,
    pub live: Live,
    pub keyboard: Option<Arc<KeyboardStatus>>,
    pub simulation: Option<crate::debug::Schedule>,
    log: SessionLog,
    saved: Receiver<[u8; 32]>,
    acquisition_index: NonZeroU64,
    configuration_revision: u64,
    shutdown: Option<ShutdownComplete>,
    camera_fault: Option<MonotonicNanos>,
    pub armed: bool,
    routine: bool,
}

impl<'a> Log<'a> {
    pub fn start(file: File, status: &'a mut RecordStatus) -> Result<Self> {
        let (sender, saved) = mpsc::channel();
        let storage = Hashed {
            file,
            hash: Sha256::new(),
            saved: sender,
        };
        let log = SessionLog::start(storage).map_err(resources)?;
        Ok(Self {
            status,
            live: Live::new(),
            keyboard: None,
            simulation: None,
            log,
            saved,
            acquisition_index: NonZeroU64::MIN,
            configuration_revision: 0,
            shutdown: None,
            camera_fault: None,
            armed: false,
            routine: true,
        })
    }

    pub fn emit(&mut self, body: EventBody) {
        self.write(&Event {
            monotonic_ns: HostNanos(MonotonicNanos::now().0),
            acquisition_index: self.acquisition_index,
            configuration_revision: self.configuration_revision,
            body,
        });
    }

    pub fn notice(&mut self, message: impl Into<String>) {
        self.emit(EventBody::Notice(Notice {
            message: message.into(),
        }));
    }

    fn keyboard_notice(&mut self) -> Option<Notice> {
        self.keyboard.take_if(|status| status.detached())?;
        Some(Notice {
            message: "Keyboard input ended because the recorder lost its terminal.".into(),
        })
    }

    fn write(&mut self, event: &Event) {
        self.live.observe(event);
        if let Some(schedule) = &mut self.simulation {
            schedule.observe(&event.body);
        }
        // A failed start can request shutdown before there is a capture
        // to report an integrity fault against.
        if matches!(&event.body, EventBody::IntegrityFault(_))
            || matches!(&event.body, EventBody::ShutdownRequested(stop)
                if stop.reason == StopReason::IntegrityFault)
        {
            // Stopping the cameras can take longer than the diagnostics
            // window. The first fault is the one that prompted the stop.
            self.camera_fault
                .get_or_insert(MonotonicNanos(event.monotonic_ns.0));
        }
        match &event.body {
            // Retiring a dead process can first reveal its fault after end()
            // has already reported that process's diagnostics.
            EventBody::RecoveryRestarting(_) | EventBody::TuningRestarting(_) => {
                self.camera_fault = None;
            }
            EventBody::Lifecycle(state) if state.state == LifecycleState::Armed => {
                self.armed = true
            }
            EventBody::AcquisitionStopped(end)
                if end.frame_triggers_stopped != Some(true)
                    || end.observation_losses != 0
                    || !end.integrity_faults.is_empty()
                    || end.transport_counter_error.is_some()
                    || end.ready_frame_count_error.is_some() =>
            {
                self.routine = false;
            }
            EventBody::ShutdownComplete(end)
                if end.stopped.outstanding_segments != 0
                    || end.summary.accepted() != 0
                    || end.summary.rejected != 0
                    || !matches!(
                        (
                            &end.stopped.acknowledgement_output,
                            end.stopped.frame_triggers_stopped
                        ),
                        (AcknowledgementOutput::Low, Some(true))
                            | (AcknowledgementOutput::NotOpened, None)
                    ) =>
            {
                self.routine = false;
            }
            EventBody::Request(_)
            | EventBody::FrameLoss(_)
            | EventBody::WriterFailure(_)
            | EventBody::PreviewFailure(_)
            | EventBody::RecoveryStarted(_)
            | EventBody::RecoveryRetry(_)
            | EventBody::RecoveryCancelled(_)
            | EventBody::RecoveryFailed(_)
            | EventBody::ConfigurationApplied(_)
            | EventBody::TuningOverwrite(_)
            | EventBody::TuningOperationFailed(_)
            | EventBody::CleanupFailure(_)
            | EventBody::IntegrityFault(_)
            | EventBody::Failure(_)
            | EventBody::Notice(_) => self.routine = false,
            _ => {}
        }
        // The session sees a failure immediately. Closing checks the last writes too.
        let _ = self.log.append(event);
        self.status.event(event);
    }

    /// A process that never greeted the recorder has no end report.
    pub fn launch_failed(&mut self, error: &StartError) {
        if let StartError::NoAnswer { output, .. } = error {
            self.camera_output(output, true, None, false);
        }
    }

    /// An opening failure can also precede a slow close.
    pub fn opening_failed(&mut self) {
        self.camera_fault = Some(MonotonicNanos::now());
    }

    fn camera_output(
        &mut self,
        output: &Output,
        failed: bool,
        fault: Option<MonotonicNanos>,
        failed_exit: bool,
    ) {
        let text = if self.status.is_verbose() {
            Cow::Borrowed(output.text.as_str())
        } else {
            output.recent(fault, failed_exit)
        };
        self.status
            .camera_output(&text, failed || fault.is_some() || failed_exit);
    }

    /// Cleanup runs in a different process with its own output.
    pub fn cleanup_output(&mut self, output: &Output, failed: bool) {
        self.camera_output(output, false, None, failed);
    }

    pub fn end(&mut self, end: &End, failed: bool) {
        let fault = self.camera_fault.take();
        let close = end.release.as_ref().and_then(close_failure);
        let failed_exit = end.failure.is_some()
            || end.exit != Exit::Reason(ExitReason::Finished)
            || close.is_some();
        self.routine &= !(failed || failed_exit);
        self.camera_output(&end.output, failed, fault, failed_exit);
        if let Some(failure) = close {
            self.emit(failure);
        }
        match end.exit {
            Exit::Reason(ExitReason::Finished) => {}
            Exit::Reason(ExitReason::Panicked) => {
                self.notice("A thread of the camera process panicked.")
            }
            other => self.notice(other.to_string()),
        }
    }

    pub fn failed(&mut self, error: &RecordError) {
        let error_type = match error.problem {
            RecordProblem::Interrupted => ErrorType::Interrupted,
            RecordProblem::Hardware | RecordProblem::HardwareFault => ErrorType::Hardware,
            RecordProblem::Configuration => ErrorType::Configuration,
            RecordProblem::Resources => ErrorType::Resources,
            RecordProblem::Acquisition => ErrorType::Acquisition,
            RecordProblem::Publication => ErrorType::Publication,
            RecordProblem::Discovery => ErrorType::Discovery,
            RecordProblem::Other => ErrorType::Internal,
        };
        // For an interruption the reason alone says only what went wrong during cleanup.
        let message = if error.problem == RecordProblem::Interrupted {
            Failure::from(error.clone()).to_string()
        } else {
            error.reason.clone()
        };
        self.emit(EventBody::Failure(SessionFailure {
            error_type,
            message,
            diagnostic: error.diagnostic.clone(),
        }));
    }

    /// The notices of the session are known only after it has given us its totals.
    pub fn close(mut self, run: Option<RunDirectory>, outputs: Outputs) -> Result<bool> {
        // The reader can finish after the session's last turn. It has been
        // joined by now, so no later notice can follow shutdown-complete.
        if let Some(notice) = self.keyboard_notice() {
            self.emit(EventBody::Notice(notice));
        }
        let shutdown = self.shutdown.take().unwrap_or_else(|| {
            let mut end = ShutdownComplete::without_hardware();
            (end.summary, end.stopped.outstanding_segments) = self.status.counts_so_far();
            end.stopped.acknowledgement_output = match outputs {
                Outputs::Untouched => AcknowledgementOutput::NotOpened,
                Outputs::Unknown => AcknowledgementOutput::Unknown,
                Outputs::Safe => {
                    end.stopped.frame_triggers_stopped = Some(true);
                    AcknowledgementOutput::Low
                }
            };
            end
        });
        self.emit(EventBody::ShutdownComplete(shutdown));
        if let Some(error) = self.log.close(CLOSE).failure {
            return Err(resources(error));
        }
        let Some(run) = run else {
            return Ok(false);
        };
        let hash = self
            .saved
            .try_recv()
            .map_err(|_| resources("missing session log hash"))?;
        if !self.routine {
            let path = run.path().to_owned();
            let check = Step::start("check-run", move || run.check_session_files(hash))
                .map_err(resources)?;
            check
                .within(CLOSE)
                .ok_or_else(|| {
                    resources("the disk did not finish checking the session files in time")
                })?
                .map_err(|reason| {
                    resources(format!(
                        "Cannot verify the session files in {}: {reason}",
                        path.display()
                    ))
                })?;
            return Ok(false);
        }
        let removal =
            Step::start("unused-run", move || run.remove_unused(Some(hash))).map_err(resources)?;
        let result = removal
            .within(CLOSE)
            .ok_or_else(|| resources("the disk has not finished removing the unused run"))?;
        Ok(matches!(result.map_err(resources)?, Removal::Removed))
    }
}

impl EventSink for &mut Log<'_> {
    fn published(&mut self, path: &Path, metadata: &Metadata, segment: &SegmentRef) {
        self.live.published(path, metadata, segment);
    }

    fn offer(&mut self, images: &cam_recorder_images::ImageLease, finished: MonotonicNanos) {
        self.live.offer(images, finished);
    }

    fn retiring(&mut self, disposition: cam_recorder_session::Disposition) {
        self.live.retiring(disposition);
    }

    fn update(&mut self) -> Option<cam_recorder_events::PreviewFailure> {
        self.live.update()
    }

    fn take_notice(&mut self) -> Option<Notice> {
        self.keyboard_notice()
    }

    fn append(&mut self, event: &Event) {
        // The next open, including a failed one, belongs to the new acquisition.
        // Keep this context even when we defer the final event until after cleanup.
        self.acquisition_index = match &event.body {
            EventBody::RecoveryRestarting(restart) => restart.next_acquisition_index,
            EventBody::TuningRestarting(restart) => restart.next_acquisition_index,
            _ => event.acquisition_index,
        };
        // A writer can still be reporting a recording made with older settings.
        if event.body.segment().is_none() {
            self.configuration_revision = event.configuration_revision;
        }
        if let EventBody::ShutdownComplete(shutdown) = &event.body {
            self.shutdown = Some(shutdown.clone());
        } else if matches!(event.body, EventBody::CameraTiming(_))
            && let Some(preview) = self.live.timing()
        {
            let mut measured = event.clone();
            if let EventBody::CameraTiming(timing) = &mut measured.body {
                timing.preview = Some(preview);
            }
            self.write(&measured);
        } else {
            self.write(event);
        }
    }

    fn failure(&mut self) -> Option<String> {
        self.log.failure().map(|error| error.to_string())
    }
}

#[test]
fn a_panic_before_the_summary_keeps_the_counts_of_the_recordings() {
    use cam_recorder_events::{LogReader, StatusStream};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let mut status = RecordStatus::json(StatusStream::disabled(), StatusStream::disabled());
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut log = Log::start(file.reopen().unwrap(), &mut status).unwrap();
    let events = include_bytes!("../../../events/tests/session.jsonl");
    let result = catch_unwind(AssertUnwindSafe(|| {
        for entry in LogReader::new(&events[..]) {
            let event = entry.content.unwrap().into_event().unwrap();
            log.write(&event);
            if matches!(event.body, EventBody::WriterComplete(_)) {
                panic!("after publication");
            }
        }
    }));
    assert!(result.is_err());
    log.close(None, Outputs::Safe).unwrap();
    let text = std::fs::read_to_string(file.path()).unwrap();
    let last: serde_json::Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    assert_eq!(last["summary"]["saved_valid"], 1);
    assert_eq!(last["acknowledgement_output"], "low");
}

#[cfg(test)]
fn example(name: &str) -> Event {
    let events = include_bytes!("../../../events/tests/session.jsonl");
    cam_recorder_events::LogReader::new(&events[..])
        .map(|entry| entry.content.unwrap().into_event().unwrap())
        .find(|event| event.body.name() == name)
        .unwrap()
}

#[test]
fn command_events_follow_the_restart_even_before_startup_and_during_cleanup() {
    use cam_recorder_events::{LogReader, StatusStream};

    let mut status = RecordStatus::json(StatusStream::disabled(), StatusStream::disabled());
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut log = Log::start(file.reopen().unwrap(), &mut status).unwrap();
    let mut restart = example("recovery-restarting");
    restart.configuration_revision = 3;
    (&mut log).append(&restart);
    log.notice("Reopening");
    let mut writer = example("writer-complete");
    writer.acquisition_index = NonZeroU64::new(2).unwrap();
    writer.monotonic_ns = HostNanos(MonotonicNanos::now().0);
    (&mut log).append(&writer);
    log.notice("Saving");
    let mut end = example("shutdown-complete");
    end.configuration_revision = 3;
    end.monotonic_ns = HostNanos(MonotonicNanos::now().0);
    (&mut log).append(&end);
    log.notice("Cleanup");
    log.close(None, Outputs::Safe).unwrap();

    let bytes = std::fs::read(file.path()).unwrap();
    let events: Vec<_> = LogReader::new(&bytes[..])
        .map(|entry| {
            let event = entry.content.unwrap().into_event().unwrap();
            (
                event.body.name(),
                event.acquisition_index.get(),
                event.configuration_revision,
            )
        })
        .collect();
    assert_eq!(
        events,
        [
            ("recovery-restarting", 1, 3),
            ("notice", 2, 3),
            ("writer-complete", 2, writer.configuration_revision),
            ("notice", 2, 3),
            ("notice", 2, 3),
            ("shutdown-complete", 2, 3),
        ]
    );
}

#[test]
fn a_tuning_restart_changes_the_acquisition_before_the_revision() {
    use cam_recorder_events::{LogReader, StatusStream, Stopped, TuningRestarting};

    let mut status = RecordStatus::json(StatusStream::disabled(), StatusStream::disabled());
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut log = Log::start(file.reopen().unwrap(), &mut status).unwrap();
    let mut restart = example("recovery-restarting");
    restart.configuration_revision = 3;
    restart.body = EventBody::TuningRestarting(TuningRestarting {
        next_acquisition_index: NonZeroU64::new(2).unwrap(),
        stopped: Stopped {
            acknowledgement_output: AcknowledgementOutput::Low,
            frame_triggers_stopped: Some(true),
            outstanding_segments: 0,
        },
    });
    (&mut log).append(&restart);
    log.notice("Checking the new settings");
    log.close(None, Outputs::Safe).unwrap();
    let bytes = std::fs::read(file.path()).unwrap();
    let notice = LogReader::new(&bytes[..])
        .nth(1)
        .unwrap()
        .content
        .unwrap()
        .into_event()
        .unwrap();
    assert_eq!(notice.body.name(), "notice");
    assert_eq!(notice.acquisition_index.get(), 2);
    assert_eq!(notice.configuration_revision, 3);
}

#[cfg(test)]
fn assert_kept_without_requests(event: Event) {
    use cam_recorder_events::{LogReader, StatusStream};

    let directory = tempfile::tempdir().unwrap();
    let mut run = RunDirectory::create(directory.path(), std::time::SystemTime::now()).unwrap();
    let path = run.path().to_owned();
    run.save_settings(0, "# synthetic settings").unwrap();
    let mut status = RecordStatus::json(StatusStream::disabled(), StatusStream::disabled());
    let mut log = Log::start(run.create_log().unwrap(), &mut status).unwrap();
    (&mut log).append(&event);
    assert!(
        !log.close(Some(run), Outputs::Safe).unwrap(),
        "{}",
        event.body.name()
    );
    let bytes = std::fs::read(path.join("runtime.jsonl")).unwrap();
    let first = LogReader::new(&bytes[..]).next().unwrap().content.unwrap();
    assert_eq!(first.into_event(), Some(event));
}

#[test]
fn a_failed_open_keeps_even_a_run_without_requests() {
    assert_kept_without_requests(example("recovery-retry"));
}

#[test]
fn a_tuning_overwrite_keeps_even_a_run_without_requests() {
    // Saving the initial settings can change the operator's file without
    // adding a revision file to the run directory.
    let mut overwrite = example("tuning-overwrite");
    overwrite.configuration_revision = 0;
    assert_kept_without_requests(overwrite);
}

#[test]
fn a_failed_tuning_operation_keeps_even_a_run_without_requests() {
    assert_kept_without_requests(example("tuning-operation-failed"));
}

#[test]
fn applied_settings_keep_even_a_run_without_requests() {
    // The log must survive even if the revision file is no longer there.
    assert_kept_without_requests(example("configuration-applied"));
}

#[test]
fn preview_warnings_and_deferred_shutdown_keep_the_session_indices() {
    use cam_recorder_events::{PreviewFailure, StatusStream};
    let mut status = RecordStatus::json(StatusStream::disabled(), StatusStream::disabled());
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut log = Log::start(file.reopen().unwrap(), &mut status).unwrap();
    (&mut log).append(&Event {
        monotonic_ns: HostNanos(1),
        acquisition_index: NonZeroU64::new(3).unwrap(),
        configuration_revision: 2,
        body: EventBody::ShutdownComplete(ShutdownComplete::without_hardware()),
    });
    log.emit(EventBody::PreviewFailure(PreviewFailure {
        message: "preview did not stop".into(),
    }));
    log.close(None, Outputs::Untouched).unwrap();
    let text = std::fs::read_to_string(file.path()).unwrap();
    assert_eq!(text.lines().count(), 2);
    for line in text.lines() {
        let event: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(event["acquisition_index"], 3);
        assert_eq!(event["configuration_revision"], 2);
    }
}
