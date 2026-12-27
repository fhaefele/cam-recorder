use std::{
    fs::File,
    path::Path,
    sync::Arc,
    thread::{self, JoinHandle},
    time::Instant,
};

use cam_recorder_camera_protocol::{FromCameras, ReleaseReport, Role};

use crate::{
    CameraProgram, Exit, Keeper, LaunchId, Limits, Output, StartError,
    child::{Child, Stuck},
};

/// What the cleanup after a camera process has reached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanUpEnd {
    /// The camera process this report follows, if any. Discovery has no capture.
    pub launch: Option<LaunchId>,
    /// Without a report, the reason for the operator.
    pub report: Result<ReleaseReport, String>,
    /// A valid report can precede a crash or a timeout. It still describes
    /// the outputs and any release failure, but cannot authorize a restart.
    pub exit_error: Option<String>,
    pub output: Output,
}

impl CleanUpEnd {
    /// Whether the pulses, their exported output and the acknowledgement are known to be off.
    pub fn outputs_are_safe(&self) -> bool {
        self.report
            .as_ref()
            .is_ok_and(ReleaseReport::outputs_are_safe)
    }

    /// Whether the helper finished normally in time and confirmed safe outputs and release.
    pub fn is_complete(&self) -> bool {
        self.exit_error.is_none()
            && self
                .report
                .as_ref()
                .is_ok_and(|report| report.outputs_are_safe() && report.released.is_ok())
    }

    pub(crate) fn failed(reason: String) -> Self {
        Self {
            launch: None,
            report: Err(reason),
            exit_error: None,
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
        path: &Path,
        keeper: Option<Arc<Keeper>>,
        launch: Option<LaunchId>,
    ) -> Result<Self, Box<CleanUpEnd>> {
        let (program, limits, device) = (program.clone(), limits.clone(), Arc::clone(device));
        let path = path.to_owned();
        let thread = thread::Builder::new().name("camera cleanup".to_owned());
        thread
            .spawn(move || {
                let (mut end, stuck) = run(&program, &limits, &device, &path, keeper.as_deref());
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

pub(super) fn run(
    program: &CameraProgram,
    limits: &Limits,
    device: &Arc<File>,
    path: &Path,
    keeper: Option<&Keeper>,
) -> (CleanUpEnd, Option<Stuck>) {
    let deadline = Instant::now() + limits.clean_up;
    // No acknowledgement from the keeper is needed to make outputs safe.
    // If the recorder dies during cleanup, the inherited writer forbids a
    // second cleanup until this helper, too, has stopped using the board.
    let barrier = keeper.and_then(Keeper::cleanup_barrier);
    let (mut child, socket) =
        match Child::start_until(program, Role::CleanUp, device, barrier, deadline) {
            Ok(started) => started,
            Err((error, stuck)) => {
                let error = StartError::Program(error);
                return (CleanUpEnd::failed(error.to_string()), stuck);
            }
        };
    if let Some(keeper) = keeper {
        child.announce_cleanup(keeper);
    }
    // Even the keeper itself must repeat this check after a slow exec.
    // The path can now point at another file, or another user may have
    // opened the board independently of our lock.
    if let Err(error) = crate::check_access(device, path) {
        let exit = child.kill(limits.kill);
        return (
            CleanUpEnd::failed(error.to_string()),
            (exit == Exit::StillRunning).then_some(Stuck::Running(child)),
        );
    }
    // Another version can mean something else with the same bytes.
    let greeted = child.greet(&socket, deadline, None).is_ok();
    let mut answer = child.report(&socket, deadline, limits.kill);
    let work = "the cleanup of the cameras";
    let report = match answer.message.take() {
        Some(FromCameras::CleanedUp(report)) if greeted => Ok(report),
        _ => Err(answer.failure(work)),
    };
    let exit_error = (report.is_ok() && !answer.finished()).then(|| answer.failure(work));
    let end = CleanUpEnd {
        launch: None,
        report,
        exit_error,
        output: child.output(),
    };
    if greeted
        && answer.exit != Exit::StillRunning
        && let Some(keeper) = keeper
    {
        // A cleanup can confirm the outputs, but the prior uncertain DMA
        // stop still requires a full settling interval.
        keeper.retired(false);
    }
    (
        end,
        (answer.exit == Exit::StillRunning).then_some(Stuck::Running(child)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, sync::Mutex, time::Duration};

    #[test]
    fn orphan_cleanup_rechecks_the_locked_device_after_spawning() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("device");
        let trace = root.path().join("greeting");
        let device = Arc::new(File::create(&path).unwrap());
        device.try_lock().unwrap();
        crate::check_access(&device, &path).unwrap();
        let gate = Arc::new(Mutex::new(()));
        let blocked = gate.lock().unwrap();
        let program = CameraProgram {
            path: "/bin/sh".into(),
            arguments: ["-c", r#"dd bs=1 count=1 of="$TRACE" 2>/dev/null"#]
                .map(Into::into)
                .into(),
            environment: vec![("TRACE".into(), trace.clone().into())],
            before_spawn: Some(Arc::clone(&gate)),
        };
        thread::scope(|scope| {
            let worker = scope.spawn(|| run(&program, &Limits::default(), &device, &path, None));
            // Child::start_until has cloned the program for its spawn worker.
            let deadline = Instant::now() + Duration::from_secs(5);
            while Arc::strong_count(&gate) < 3 {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
            }
            fs::rename(&path, root.path().join("original")).unwrap();
            File::create(&path).unwrap();
            drop(blocked);
            let (end, stuck) = worker.join().unwrap();
            assert!(stuck.is_none());
            assert!(end.report.unwrap_err().contains("device file has changed"));
        });
        assert!(fs::read(trace).unwrap_or_default().is_empty());
    }
}
