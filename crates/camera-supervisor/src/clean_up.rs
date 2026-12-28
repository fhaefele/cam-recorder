use std::{
    fs::File,
    path::Path,
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::Instant,
};

use cam_recorder_camera_protocol::{FromCameras, ReleaseReport, Role};

use crate::{
    BOARD_SETTLES, CameraProgram, Exit, Keeper, LaunchId, Limits, Output, StartError, check_access,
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
pub struct CleanUp {
    worker: JoinHandle<()>,
    // Keep Supervisor shareable. Only wait consumes this receiver.
    result: Mutex<mpsc::Receiver<Progress>>,
}

#[derive(Debug)]
enum Progress {
    Finished(CleanUpEnd, Option<Stuck>),
    WaitingForSpawn(CleanUpEnd),
}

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
        let (send, receive) = mpsc::sync_channel(1);
        let worker_launch = launch.clone();
        let worker = thread::Builder::new()
            .name("camera cleanup".to_owned())
            .spawn(move || {
                let (mut end, stuck) = run(&program, &limits, &device, &path, keeper.as_deref());
                end.launch = worker_launch;
                if let Some(Stuck::Starting(spawn)) = stuck {
                    // Report the failure immediately. Even a successful late attempt
                    // cannot authorize recovery or replace this launch's error.
                    let _ = send.send(Progress::WaitingForSpawn(end));
                    retry_after_spawn(spawn, &program, &limits, &device, &path, keeper.as_deref());
                    thread::sleep(BOARD_SETTLES);
                } else {
                    let _ = send.send(Progress::Finished(end, stuck));
                }
            })
            .map_err(|error| {
                let mut end = CleanUpEnd::failed(format!("cannot start a thread: {error}"));
                end.launch = launch;
                Box::new(end)
            })?;
        Ok(Self {
            worker,
            result: Mutex::new(receive),
        })
    }

    /// The recorder never joins a worker waiting for a stalled launch.
    pub fn wait(self) -> (CleanUpEnd, Option<Stuck>) {
        let result = self.result.into_inner().unwrap().recv();
        if let Ok(Progress::WaitingForSpawn(end)) = result {
            return (end, Some(Stuck::Starting(self.worker)));
        }
        // A normal cleanup relinquishes its copies of the keeper and device
        // before the supervisor proceeds. Propagate a worker panic as before.
        self.worker
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        let Ok(Progress::Finished(end, stuck)) = result else {
            unreachable!("cleanup ended without reporting its result")
        };
        (end, stuck)
    }
}

/// For a detached waiter or the orphan keeper only. Either owns the locked
/// device until the last cleanup helper has really exited.
pub(super) fn run_to_end(
    program: &CameraProgram,
    limits: &Limits,
    device: &Arc<File>,
    path: &Path,
    keeper: Option<&Keeper>,
) -> CleanUpEnd {
    let (end, stuck) = run(program, limits, device, path, keeper);
    match stuck {
        Some(Stuck::Running(child)) => child.reap(),
        Some(Stuck::Starting(spawn)) => {
            retry_after_spawn(spawn, program, limits, device, path, keeper)
        }
        None => (),
    }
    end
}

fn retry_after_spawn(
    spawn: JoinHandle<()>,
    program: &CameraProgram,
    limits: &Limits,
    device: &Arc<File>,
    path: &Path,
    keeper: Option<&Keeper>,
) {
    // The spawn worker kills and reaps any late, ungreeted helper. Only
    // afterwards can another helper open the same board. Try exactly once.
    if spawn.join().is_err() || check_access(device, path).is_err() {
        return;
    }
    // Only run can confirm a greeting and retire the keeper. Even a running
    // helper may have been killed before its greeting after a failed access
    // check. Reaping it proves exit alone.
    let (_, stuck) = run(program, limits, device, path, keeper);
    match stuck {
        Some(Stuck::Starting(worker)) => {
            let _ = worker.join();
        }
        Some(Stuck::Running(child)) => child.reap(),
        None => (),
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
    if let Err(error) = check_access(device, path) {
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
            stalled_spawns: None,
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
