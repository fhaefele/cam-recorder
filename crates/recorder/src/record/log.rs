//! One order for the session log and the status, including failures during startup.

use super::{
    connected::{Result, resources},
    live::Live,
};
use crate::{RecordError, RecordProblem};
use cam_recorder_camera_protocol::{ExitReason, MonotonicNanos};
use cam_recorder_camera_supervisor::{End, Exit, Outputs};
use cam_recorder_events::{
    AcknowledgementOutput, CleanupFailure, CleanupStage, ErrorType, Event, EventBody, Failure,
    HostNanos, LifecycleState, LogStorage, Notice, RecordStatus, SessionFailure, SessionLog,
    ShutdownComplete,
};
use cam_recorder_output::{Removal, RunDirectory};
use cam_recorder_requests::Step;
use cam_recorder_session::EventSink;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io,
    num::NonZeroU64,
    sync::mpsc::{self, Receiver, Sender},
    time::Duration,
};

const CLOSE: Duration = Duration::from_secs(3);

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
    acquisition: NonZeroU64,
    revision: u64,
    log: SessionLog,
    saved: Receiver<[u8; 32]>,
    shutdown: Option<ShutdownComplete>,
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
            acquisition: NonZeroU64::MIN,
            revision: 0,
            log,
            saved,
            shutdown: None,
            armed: false,
            routine: true,
        })
    }

    pub fn emit(&mut self, body: EventBody) {
        self.write(&Event {
            monotonic_ns: HostNanos(MonotonicNanos::now().0),
            acquisition_index: self.acquisition,
            configuration_revision: self.revision,
            body,
        });
    }

    pub fn notice(&mut self, message: impl Into<String>) {
        self.emit(EventBody::Notice(Notice {
            message: message.into(),
        }));
    }

    fn write(&mut self, event: &Event) {
        self.live.observe(&event.body);
        match &event.body {
            EventBody::Lifecycle(state) if state.state == LifecycleState::Armed => {
                self.armed = true
            }
            EventBody::Request(_)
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

    pub fn stop_preview(&mut self, outcome: Option<&cam_recorder_session::Outcome>) {
        if let Some(failure) = self.live.stop(outcome) {
            self.emit(EventBody::PreviewFailure(failure));
        }
    }

    pub fn end(&mut self, end: &End, failed: bool) {
        let failed = failed
            || end.failure.is_some()
            || end.exit != Exit::Reason(ExitReason::Finished)
            || end.release.as_ref().is_some_and(|r| r.released.is_err());
        self.status.camera_output(&end.output.text, failed);
        if let Some(release) = &end.release
            && let Err(error) = &release.released
        {
            self.emit(EventBody::CleanupFailure(CleanupFailure {
                stage: CleanupStage::HardwareClose,
                error_type: ErrorType::Hardware,
                message: error.to_string(),
            }));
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
        // Capture may have unwound before the session produced an outcome.
        self.stop_preview(None);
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
    fn offer(&mut self, images: &cam_recorder_images::ImageLease, finished: MonotonicNanos) {
        self.live.offer(images, finished);
    }

    fn update(&mut self) -> Option<cam_recorder_events::PreviewFailure> {
        self.live.update()
    }

    fn append(&mut self, event: &Event) {
        self.acquisition = event.acquisition_index;
        if event.body.segment().is_none() {
            self.revision = event.configuration_revision;
        }
        if let EventBody::ShutdownComplete(shutdown) = &event.body {
            self.shutdown = Some(shutdown.clone());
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
