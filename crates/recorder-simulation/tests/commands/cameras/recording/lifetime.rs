//! The device must stay locked even if the recorder dies during a transfer.

use super::*;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::retry_on_intr,
    process::{PidfdFlags, pidfd_open},
};
use std::{fs::TryLockError, os::fd::OwnedFd};

/// Reap our own recorder even when an assertion fails during capture.
struct Recorder(Child);

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Recorder {
    fn running(rig: &Rig) -> Self {
        let recorder = Self(rig.start());
        rig.wait_on_board(|board| board.has_begun(Step::StartTriggers) && board.pulses_running);
        recorder
    }
}

/// The recorder starts its children on worker threads. Keep a pidfd so
/// that neither a delayed reap nor a reused PID changes the observation.
pub(super) fn watch(child: &Child, executable: &str) -> Option<OwnedFd> {
    let wanted = fs::canonicalize(executable).unwrap();
    let tasks = fs::read_dir(format!("/proc/{}/task", child.id())).unwrap();
    for task in tasks {
        let path = task.unwrap().path().join("children");
        // A worker can have ended since the directory was read.
        let Ok(children) = fs::read_to_string(path) else {
            continue;
        };
        for id in children.split_whitespace() {
            let pid = Pid::from_raw(id.parse().unwrap()).unwrap();
            let Ok(fd) = pidfd_open(pid, PidfdFlags::empty()) else {
                continue;
            };
            if fs::read_link(format!("/proc/{id}/exe")).is_ok_and(|exe| exe == wanted) {
                return Some(fd);
            }
        }
    }
    None
}

fn ended(process: &OwnedFd) -> bool {
    let mut fds = [PollFd::new(process, PollFlags::IN)];
    retry_on_intr(|| poll(&mut fds, Some(&Timespec::default()))).unwrap();
    fds[0].revents().contains(PollFlags::IN)
}

fn locked(file: &File) -> bool {
    match file.try_lock() {
        Ok(()) => false,
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(error)) => panic!("{error}"),
    }
}

#[test]
fn a_clean_close_returns_the_device_by_the_time_record_exits() {
    let rig = Rig::recording();
    let mut recorder = Recorder::running(&rig);
    let cameras = watch(&recorder.0, CAMERAS).expect("camera process");
    let keeper = watch(&recorder.0, PROGRAM);
    let device = File::open(&rig.device).unwrap();
    assert!(locked(&device));
    wait_for(&rig.session, "trigger-eligibility");
    signal(&recorder.0, Signal::INT);
    let until = Instant::now() + Duration::from_secs(10);
    while recorder.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < until, "{}", rig.output("stderr"));
        thread::sleep(Duration::from_millis(2));
    }
    assert!(
        recorder.0.wait().unwrap().success(),
        "{}",
        rig.output("stderr")
    );
    assert!(!locked(&device));
    assert!(ended(&cameras) && ended(&keeper.expect("device keeper")));
    let board = rig.board();
    assert!(board.is_safe() && board.closed && !board.has_begun(Step::CleanUp));
}

#[test]
fn a_crash_while_stopping_pulses_after_recorder_death_requires_cleanup() {
    orphan(Step::StopTriggers, Fault::Crash);
}

#[test]
fn the_settling_interval_starts_after_a_hung_camera_process_dies() {
    orphan(Step::StopAcquisition, Fault::Hang);
}

fn orphan(step: Step, fault: Fault) {
    let mut rig = Rig::recording();
    rig.script.faults.push(PlannedFault::new(step, fault));
    let mut recorder = Recorder::running(&rig);
    let cameras = watch(&recorder.0, CAMERAS).expect("camera process");
    let keeper = watch(&recorder.0, PROGRAM);
    let device = File::open(&rig.device).unwrap();
    assert!(locked(&device));
    assert!(!rig.board().has_begun(step));

    let mut last_alive = Instant::now();
    assert!(!ended(&cameras));
    recorder.0.kill().unwrap();
    recorder.0.wait().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while locked(&device) {
        // Sample before polling to exclude scheduling delays from the
        // minimum time the device has to stay locked after the last live poll.
        let now = Instant::now();
        if !ended(&cameras) {
            last_alive = now;
        }
        assert!(Instant::now() < deadline, "the device stayed locked");
        thread::sleep(Duration::from_millis(2));
    }
    assert!(
        ended(&cameras) && last_alive.elapsed() >= Duration::from_secs(1),
        "early unlock"
    );
    let board = rig.board();
    assert!(board.has_begun(step) && board.is_safe(), "{board:?}");
    let cleanups = board.log.iter().filter(|line| *line == "begin CleanUp");
    assert_eq!(cleanups.count(), 1, "{board:?}");
    let keeper = keeper.expect("device keeper");
    while !ended(&keeper) {
        assert!(Instant::now() < deadline, "the keeper did not end");
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn the_keeper_resumes_a_stopped_simulated_camera_after_recorder_death() {
    let rig = Rig::recording();
    resume_after_death(&rig, Recorder::running(&rig));
}

#[test]
fn the_keeper_resumes_a_stopped_cleanup_before_retrying_it() {
    let mut rig = Rig::recording();
    rig.script.faults.push(PlannedFault::new(
        Step::CleanUp,
        Fault::Slow(Duration::from_secs(2)),
    ));
    let recorder = Recorder::running(&rig);
    let camera = watch(&recorder.0, CAMERAS).expect("camera process");
    rustix::process::pidfd_send_signal(&camera, Signal::KILL).unwrap();
    rig.wait_on_board(|board| board.has_begun(Step::CleanUp));
    assert!(ended(&camera));
    resume_after_death(&rig, recorder);

    // The first cleanup holds the simulated board exclusively. It must
    // finish lowering the outputs before the keeper can open the board.
    let board = rig.board();
    let attempts: Vec<_> = board
        .log
        .iter()
        .enumerate()
        .filter_map(|(i, line)| (line == "begin CleanUp").then_some(i))
        .collect();
    assert_eq!(attempts.len(), 2, "{board:?}");
    assert!(
        board.log[attempts[0]..attempts[1]]
            .iter()
            .any(|line| line == "pulses off"),
        "{board:?}"
    );
}

fn resume_after_death(rig: &Rig, mut recorder: Recorder) {
    use rustix::process::pidfd_send_signal;
    use std::os::fd::AsRawFd;

    // Even a failed assertion must leave the simulated camera able to exit.
    struct Resume(OwnedFd);
    impl Drop for Resume {
        fn drop(&mut self) {
            let _ = pidfd_send_signal(&self.0, Signal::CONT);
        }
    }

    let camera = Resume(watch(&recorder.0, CAMERAS).expect("camera process"));
    let keeper = watch(&recorder.0, PROGRAM).expect("device keeper");
    let device = File::open(&rig.device).unwrap();
    let pid_line = |fd: &OwnedFd| {
        let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd())).unwrap();
        info.lines()
            .find(|line| line.starts_with("Pid:"))
            .unwrap()
            .to_owned()
    };
    let target = pid_line(&camera.0);
    let pid = target.strip_prefix("Pid:").unwrap().trim();
    let keeper_info = pid_line(&keeper);
    let keeper_pid = keeper_info.strip_prefix("Pid:").unwrap().trim();
    pidfd_send_signal(&camera.0, Signal::STOP).unwrap();
    let begin = Instant::now();
    loop {
        let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
        if status.lines().any(|line| line.starts_with("State:\tT")) {
            break;
        }
        assert!(begin.elapsed() < Duration::from_secs(2));
        thread::sleep(Duration::from_millis(1));
    }
    // The cleaner's notification is one-way. Let the keeper inspect
    // the actual child while the recorder is still its parent.
    let registered = || {
        fs::read_dir(format!("/proc/{keeper_pid}/fdinfo"))
            .unwrap()
            .flatten()
            .filter_map(|entry| fs::read_to_string(entry.path()).ok())
            .any(|info| info.lines().any(|line| line == target))
    };
    while !registered() {
        assert!(
            begin.elapsed() < Duration::from_secs(5),
            "unregistered helper"
        );
        thread::sleep(Duration::from_millis(5));
    }
    thread::sleep(Duration::from_millis(50));
    assert!(registered());
    let begin = Instant::now();
    recorder.0.kill().unwrap();
    recorder.0.wait().unwrap();
    while !ended(&camera.0) {
        assert!(locked(&device), "camera still exists");
        assert!(
            begin.elapsed() < Duration::from_secs(10),
            "camera stayed stopped"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(begin.elapsed() > Duration::from_secs(2));
    while !ended(&keeper) {
        assert!(
            begin.elapsed() < Duration::from_secs(15),
            "keeper did not exit"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!locked(&device));
    let board = rig.board();
    assert!(
        board.is_safe() && board.has_begun(Step::CleanUp),
        "{board:?}"
    );
}

#[test]
fn the_keeper_and_recorder_resolve_the_same_camera_program_on_path() {
    let mut rig = Rig::recording();
    let executable = PathBuf::from(CAMERAS);
    rig.program = executable.file_name().unwrap().to_str().unwrap().to_owned();
    let paths = std::env::var_os("PATH").unwrap();
    let search = std::iter::once(executable.parent().unwrap().to_path_buf())
        .chain(std::env::split_paths(&paths));
    let mut command = start("", &rig.session);
    command.env("PATH", std::env::join_paths(search).unwrap());
    rig.configure(&mut command);
    let child = rig.spawn(command);
    wait_for(&rig.session, "trigger-eligibility");
    signal(&child, Signal::INT);
    rig.finish(child, 0);
    assert!(rig.board().has_begun(Step::StartTriggers));
}

#[test]
fn a_different_executable_cannot_receive_a_capture_greeting() {
    use std::os::unix::fs::PermissionsExt;
    let mut rig = Rig::recording();
    let wrapper = rig.session.directory.path().join("wrapper");
    fs::write(&wrapper, "#!/bin/sh\nexec \"$SIMULATED_CAMERAS\" \"$@\"\n").unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    rig.program = wrapper.to_str().unwrap().to_owned();
    let mut command = start("", &rig.session);
    rig.configure(&mut command);
    command.env("SIMULATED_CAMERAS", CAMERAS);
    let last = rig.finish(rig.spawn(command), 3);
    assert!(
        last["message"]
            .as_str()
            .unwrap()
            .contains("verify the identity"),
        "{last}"
    );
    let board = rig.board();
    assert!(board.has_begun(Step::Discover));
    assert!(!board.has_begun(Step::Open));
}
