use std::{
    thread::{self, JoinHandle},
    time::Instant,
};

use cam_recorder_camera_protocol::{
    ExitReason, FromCameras, MessageReader, ReadError, ReleaseReport, Role,
};

use crate::{
    CameraProgram, Exit, Limits, Output, StartError,
    child::{Child, ReadUntil},
};

/// What the cleanup after a camera process has reached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanUpEnd {
    /// Without a report, the reason for the operator.
    pub report: Result<ReleaseReport, String>,
    pub output: Output,
}

impl CleanUpEnd {
    /// Whether the pulses, their exported output and the acknowledgement are known to be off.
    pub fn outputs_are_safe(&self) -> bool {
        self.report
            .as_ref()
            .is_ok_and(ReleaseReport::outputs_are_safe)
    }

    /// Whether nothing uses the board any more.
    pub(crate) fn is_complete(&self) -> bool {
        self.outputs_are_safe()
            && self
                .report
                .as_ref()
                .is_ok_and(|report| report.released.is_ok())
    }

    pub(crate) fn failed(reason: String) -> Self {
        Self {
            report: Err(reason),
            output: Output::default(),
        }
    }
}

/// A cleanup process and the thread that waits for it.
#[derive(Debug)]
pub struct CleanUp(JoinHandle<(CleanUpEnd, Option<Child>)>);

impl CleanUp {
    /// Returns at once.
    pub fn start(program: &CameraProgram, limits: &Limits) -> Result<Self, Box<CleanUpEnd>> {
        let (program, limits) = (program.clone(), limits.clone());
        let thread = thread::Builder::new().name("camera cleanup".to_owned());
        thread
            .spawn(move || clean_up(&program, &limits))
            .map(Self)
            .map_err(|error| {
                Box::new(CleanUpEnd::failed(format!(
                    "cannot start a thread: {error}"
                )))
            })
    }

    /// Waits for the end. A process that could not be ended is returned as well.
    pub fn wait(self) -> (CleanUpEnd, Option<Child>) {
        self.0
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }
}

fn clean_up(program: &CameraProgram, limits: &Limits) -> (CleanUpEnd, Option<Child>) {
    let deadline = Instant::now() + limits.clean_up;
    let (mut child, socket) = match Child::start(program, Role::CleanUp) {
        Ok(started) => started,
        Err(error) => {
            let error = StartError::Program(error);
            return (CleanUpEnd::failed(error.to_string()), None);
        }
    };
    let has_answered = child.greet(&socket, deadline).is_ok();
    let mut reader = MessageReader::new();
    let mut next = |deadline| {
        let source = ReadUntil {
            socket: &socket,
            deadline,
        };
        match reader.read(source) {
            Ok(message) => message.map(Ok),
            Err(ReadError::Io(_)) => None,
            Err(error) => Some(Err(error)),
        }
    };
    let message = if has_answered { next(deadline) } else { None };
    let rest = deadline.saturating_duration_since(Instant::now());
    let mut exit = child.wait(rest);
    let killed = exit == Exit::StillRunning;
    if killed {
        exit = child.kill(limits.kill);
    }
    let report = match message {
        Some(Ok(FromCameras::CleanedUp(report))) => {
            // The connection has ended with the process.
            let is_last = next(Instant::now() + limits.exit).is_none();
            let is_denied =
                report.outputs_are_safe() && exit == Exit::Reason(ExitReason::OutputsUnknown);
            if is_last && !is_denied {
                Ok(report)
            } else {
                Err(format!(
                    "the cleanup of the cameras contradicts its own report: {exit}"
                ))
            }
        }
        _ if killed => Err("the cleanup of the cameras did not end in time".to_owned()),
        _ => Err(format!("the cleanup of the cameras failed: {exit}")),
    };
    let end = CleanUpEnd {
        report,
        output: child.output(),
    };
    (end, (exit == Exit::StillRunning).then_some(child))
}
