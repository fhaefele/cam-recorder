//! One order for the session log and the status, including failures during startup.

use super::connected::{Result, resources};
use crate::{RecordError, RecordProblem};
use cam_recorder_camera_protocol::{ExitReason, MonotonicNanos};
use cam_recorder_camera_supervisor::{End, Exit};
use cam_recorder_events::{
    CleanupFailure, CleanupStage, ErrorType, Event, EventBody, HostNanos, LifecycleState,
    LogStorage, Notice, RecordStatus, SessionFailure, SessionLog, ShutdownComplete,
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

/// Hash the actual writes on the log thread. Reopening the path could hash somebody
/// else's changes and give permission to remove them.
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
            acquisition_index: NonZeroU64::MIN,
            configuration_revision: 0,
            body,
        });
    }

    pub fn notice(&mut self, message: impl Into<String>) {
        self.emit(EventBody::Notice(Notice {
            message: message.into(),
        }));
    }

    fn write(&mut self, event: &Event) {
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

    pub fn end(&mut self, end: &End) {
        self.status.camera_output(&end.output.text);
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
            RecordProblem::Interrupted => return,
            RecordProblem::Hardware => ErrorType::Hardware,
            RecordProblem::Configuration => ErrorType::Configuration,
            RecordProblem::Resources => ErrorType::Resources,
            RecordProblem::Acquisition => ErrorType::Acquisition,
            RecordProblem::Publication => ErrorType::Publication,
            RecordProblem::Discovery => ErrorType::Discovery,
            RecordProblem::Other => ErrorType::Internal,
        };
        self.emit(EventBody::Failure(SessionFailure {
            error_type,
            message: error.reason.clone(),
            diagnostic: error.diagnostic.clone(),
        }));
    }

    /// The notices of the session are known only after it has given us its totals.
    pub fn close(mut self, run: Option<RunDirectory>) -> Result<bool> {
        let shutdown = self
            .shutdown
            .take()
            .unwrap_or_else(ShutdownComplete::without_hardware);
        self.emit(EventBody::ShutdownComplete(shutdown));
        if let Some(error) = self.log.close(CLOSE).failure {
            return Err(resources(error));
        }
        let Some(run) = run.filter(|_| self.routine) else {
            return Ok(false);
        };
        let hash = self.saved.try_recv().ok();
        let removal =
            Step::start("unused-run", move || run.remove_unused(hash)).map_err(resources)?;
        let result = removal
            .within(CLOSE)
            .ok_or_else(|| resources("the disk has not finished removing the unused run"))?;
        Ok(matches!(result.map_err(resources)?, Removal::Removed))
    }
}

impl EventSink for &mut Log<'_> {
    fn append(&mut self, event: &Event) {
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
