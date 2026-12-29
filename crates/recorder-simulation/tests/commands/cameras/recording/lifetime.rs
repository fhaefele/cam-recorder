//! The device must stay locked even if the recorder dies during a transfer.

use super::*;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::retry_on_intr,
    process::{PidfdFlags, pidfd_open, pidfd_send_signal},
};
use std::{fs::TryLockError, os::fd::OwnedFd, path::Path};

impl Recorder {
    fn running(rig: &Rig) -> Self {
        let recorder = Self(Some(rig.start()));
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
    let cameras = watch(recorder.child(), CAMERAS).expect("camera process");
    let keeper = watch(recorder.child(), PROGRAM);
    let device = File::open(&rig.device).unwrap();
    assert!(locked(&device));
    wait_for(&rig.session, "trigger-eligibility");
    signal(recorder.child(), Signal::INT);
    let until = Instant::now() + Duration::from_secs(10);
    while recorder.child().try_wait().unwrap().is_none() {
        assert!(Instant::now() < until, "{}", rig.output("stderr"));
        thread::sleep(Duration::from_millis(2));
    }
    assert!(
        recorder.child().wait().unwrap().success(),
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
    let cameras = watch(recorder.child(), CAMERAS).expect("camera process");
    let keeper = watch(recorder.child(), PROGRAM);
    let device = File::open(&rig.device).unwrap();
    assert!(locked(&device));
    assert!(!rig.board().has_begun(step));

    let mut last_alive = Instant::now();
    assert!(!ended(&cameras));
    recorder.child().kill().unwrap();
    recorder.child().wait().unwrap();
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
    resume_after_death(&rig, Recorder::running(&rig), None);
}

#[test]
fn the_keeper_resumes_a_stopped_cleanup_before_retrying_it() {
    stopped_cleanup(false);
}

#[test]
fn the_keeper_recognises_a_cleanup_queued_before_the_recorder_died() {
    stopped_cleanup(true);
}

fn stopped_cleanup(pause_keeper: bool) {
    let mut rig = Rig::recording();
    rig.script.faults.push(PlannedFault::new(
        Step::CleanUp,
        Fault::Slow(Duration::from_secs(2)),
    ));
    let mut recorder = Recorder::running(&rig);
    // If paused, the keeper cannot inspect the cleaner before its
    // parent dies, and cleanup must still start without an acknowledgement.
    let paused = pause_keeper.then(|| stop(watch(recorder.child(), PROGRAM).expect("keeper")));
    let camera = watch(recorder.child(), CAMERAS).expect("camera process");
    pidfd_send_signal(&camera, Signal::KILL).unwrap();
    rig.wait_on_board(|board| board.has_begun(Step::CleanUp));
    assert!(ended(&camera));
    resume_after_death(&rig, recorder, paused);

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

// Even a failed assertion must leave simulated processes able to exit.
struct Resume(OwnedFd);

impl Drop for Resume {
    fn drop(&mut self) {
        let _ = pidfd_send_signal(&self.0, Signal::CONT);
    }
}

fn process_id(fd: &OwnedFd) -> u32 {
    use std::os::fd::AsRawFd;
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd())).unwrap();
    info.lines()
        .find_map(|line| line.strip_prefix("Pid:"))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

#[test]
fn the_helper_maps_images_while_camera_configuration_is_blocked_then_cancels() {
    let mut rig = Rig::recording();
    rig.script
        .faults
        .push(PlannedFault::new(Step::Open, Fault::Hang));
    let mut recorder = Recorder(Some(rig.start()));
    rig.wait_on_board(|board| board.has_begun(Step::Open));
    let helper = watch(recorder.child(), CAMERAS).expect("camera process");
    let pid = process_id(&helper);
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(!ended(&helper));
        let maps = fs::read_to_string(format!("/proc/{pid}/maps")).unwrap();
        if maps.contains("memfd:cam-recorder-images") {
            break;
        }
        assert!(
            Instant::now() < until,
            "the image pool was not mapped during Open"
        );
        thread::sleep(Duration::from_millis(5));
    }
    signal(recorder.child(), Signal::INT);
    rig.finish(recorder.into_child(), 130);
    assert!(ended(&helper));
    let board = rig.board();
    assert!(board.is_safe() && board.has_begun(Step::CleanUp));
    assert!(!board.has_begun(Step::StartAcquisition));
    assert!(!board.has_begun(Step::StartTriggers));
}

fn stop(fd: OwnedFd) -> Resume {
    let pid = process_id(&fd);
    let guard = Resume(fd);
    pidfd_send_signal(&guard.0, Signal::STOP).unwrap();
    let begin = Instant::now();
    loop {
        let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
        if status.lines().any(|line| line.starts_with("State:\tT")) {
            return guard;
        }
        assert!(begin.elapsed() < Duration::from_secs(2));
        thread::sleep(Duration::from_millis(1));
    }
}

fn resume_after_death(rig: &Rig, mut recorder: Recorder, paused_keeper: Option<Resume>) {
    let camera = stop(watch(recorder.child(), CAMERAS).expect("camera process"));
    let keeper = watch(recorder.child(), PROGRAM).expect("device keeper");
    let device = File::open(&rig.device).unwrap();
    let begin = Instant::now();
    recorder.child().kill().unwrap();
    recorder.child().wait().unwrap();
    drop(paused_keeper);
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
    record_with_path(None);
}

#[test]
fn the_camera_program_search_skips_a_file_executable_only_by_other_users() {
    // Root can execute a file with any execute bit set.
    if !rustix::process::geteuid().is_root() {
        let first = tempfile::tempdir().unwrap();
        let name = Path::new(CAMERAS).file_name().unwrap();
        let shadow = first.path().join(name);
        use std::os::unix::fs::PermissionsExt;
        fs::write(&shadow, b"").unwrap();
        fs::set_permissions(shadow, fs::Permissions::from_mode(0o601)).unwrap();
        record_with_path(Some(first.path()));
    }
}

fn record_with_path(first: Option<&Path>) {
    let mut rig = Rig::recording();
    let executable = PathBuf::from(CAMERAS);
    rig.program = executable.file_name().unwrap().to_str().unwrap().to_owned();
    let paths = std::env::var_os("PATH").unwrap();
    let search = first
        .into_iter()
        .chain(executable.parent())
        .map(Path::to_path_buf)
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
    // An unverified program cannot be trusted to ground the board. The
    // simulator starts with both outputs on, so do not claim a safe exit.
    assert_eq!(end_of(rig.spawn(command)).code(), Some(3));
    let shown = lines(rig.output("stdout").as_bytes());
    let last = shown.last().unwrap();
    assert_eq!(last["exit_code"], 3);
    assert!(
        last["message"]
            .as_str()
            .unwrap()
            .contains("may still be on"),
        "{last}"
    );
    assert!(!rig.board().is_safe());
    assert!(
        last["message"]
            .as_str()
            .unwrap()
            .contains("verify the identity"),
        "{last}"
    );
    let board = rig.board();
    // The verified capture process now also performs the initial survey.
    assert!(!board.has_begun(Step::Discover));
    assert!(!board.has_begun(Step::Open));
}
