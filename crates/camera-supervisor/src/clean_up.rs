use std::{
    fs::File,
    sync::Arc,
    thread::{self, JoinHandle},
    time::Instant,
};

use cam_recorder_camera_protocol::{FromCameras, ReleaseReport, Role};

use crate::{
    CameraProgram, Exit, LaunchId, Limits, Output, StartError,
    child::{Child, Stuck},
};

/// What the cleanup after a camera process has reached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanUpEnd {
    /// The camera process this report follows, if any. Discovery has no capture.
    pub launch: Option<LaunchId>,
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

    /// Whether the cleanup confirmed both safe outputs and release of the board.
    pub fn is_complete(&self) -> bool {
        self.outputs_are_safe()
            && self
                .report
                .as_ref()
                .is_ok_and(|report| report.released.is_ok())
    }

    pub(crate) fn failed(reason: String) -> Self {
        Self {
            launch: None,
            report: Err(reason),
            output: Output::default(),
        }
    }
}

/// A cleanup process and the thread that waits for it.
#[derive(Debug)]
pub struct CleanUp(JoinHandle<(CleanUpEnd, Option<Stuck>)>);

impl CleanUp {
    /// Returns at once.
    pub fn start(
        program: &CameraProgram,
        limits: &Limits,
        device: &Arc<File>,
        launch: Option<LaunchId>,
    ) -> Result<Self, Box<CleanUpEnd>> {
        let (program, limits, device) = (program.clone(), limits.clone(), Arc::clone(device));
        let thread = thread::Builder::new().name("camera cleanup".to_owned());
        thread
            .spawn(move || {
                let (mut end, stuck) = clean_up(&program, &limits, &device);
                end.launch = launch;
                (end, stuck)
            })
            .map(Self)
            .map_err(|error| {
                Box::new(CleanUpEnd::failed(format!(
                    "cannot start a thread: {error}"
                )))
            })
    }

    /// Waits for the end. A process that could not be ended is returned as well.
    pub fn wait(self) -> (CleanUpEnd, Option<Stuck>) {
        self.0
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }
}

fn clean_up(
    program: &CameraProgram,
    limits: &Limits,
    device: &Arc<File>,
) -> (CleanUpEnd, Option<Stuck>) {
    let deadline = Instant::now() + limits.clean_up;
    let (mut child, socket) = match Child::start_until(program, Role::CleanUp, device, deadline) {
        Ok(started) => started,
        Err((error, stuck)) => {
            let error = StartError::Program(error);
            return (CleanUpEnd::failed(error.to_string()), stuck);
        }
    };
    // Another version can mean something else with the same bytes.
    let greeted = child.greet(&socket, deadline).is_ok();
    let mut answer = child.report(&socket, deadline, limits.kill);
    let report = match answer.message.take() {
        Some(FromCameras::CleanedUp(report)) if greeted => Ok(report),
        _ => Err(answer.failure("the cleanup of the cameras")),
    };
    let end = CleanUpEnd {
        launch: None,
        report,
        output: child.output(),
    };
    (
        end,
        (answer.exit == Exit::StillRunning).then_some(Stuck::Running(child)),
    )
}
