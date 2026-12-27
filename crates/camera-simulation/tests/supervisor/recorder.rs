//! Tests that need a recorder of their own, because it dies or because they count
//! its threads. This test program starts itself again for that.

use std::{
    env, fs,
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use cam_recorder_camera_process::{ENDING_LIMIT, READING_LIMIT};
use cam_recorder_camera_simulation::{Fault, Pace, PlannedFault, Script, Step};
use cam_recorder_camera_supervisor::{Outputs, Supervisor};
use cam_recorder_model::CameraName::Camera1;
use rustix::process::{Pid, Signal, kill_process};

use crate::{
    session::{capture, group, long_limits, next, simulated},
    support::{Bench, PATIENCE, START, STOP, eventually, request},
};

const SCRIPT: &str = "SYNTHETIC_SCRIPT";
const DIRECTORY: &str = "SYNTHETIC_DIRECTORY";

fn start_recorder(bench: &Bench, script: Script) -> Child {
    fs::write(bench.path("device"), "").unwrap();
    Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "recorder::is_started_by_other_tests",
            "--ignored",
            "--nocapture",
        ])
        .env(SCRIPT, script.into_argument())
        .env(DIRECTORY, bench.path(""))
        .stdout(Stdio::null())
        .spawn()
        .unwrap()
}

/// A whole session. Nothing is left of it afterwards.
#[test]
#[ignore = "other tests start this as a recorder"]
fn is_started_by_other_tests() {
    let (Some(script), Some(directory)) = (env::var_os(SCRIPT), env::var_os(DIRECTORY)) else {
        return;
    };
    let script = Script::from_argument(script.to_str().unwrap()).unwrap();
    let directory = Path::new(&directory);
    let threads = threads();
    for _ in 0..2 {
        let device = directory.join("device");
        let mut supervisor =
            Supervisor::new(simulated(script.clone()), &device, long_limits()).unwrap();
        let mut process = supervisor.start().unwrap();
        // Written under another name first, so that nobody reads a part of it.
        fs::write(directory.join("new"), process.id().to_string()).unwrap();
        fs::rename(directory.join("new"), directory.join("process")).unwrap();
        capture(&mut process, &request(2), 4, START).unwrap();
        for _ in 0..5 {
            group(&mut process).unwrap();
        }
        process
            .pulse_acknowledgement(Duration::from_millis(1))
            .unwrap();
        process.stop_capture(STOP).unwrap();
        while !matches!(
            next(&mut process).unwrap(),
            cam_recorder_camera_supervisor::Event::Stopped(Ok(_))
        ) {}
        assert_eq!(process.finish().outputs, Outputs::Safe);
        // Killed in the middle, which also starts a cleanup.
        let mut process = supervisor.start().unwrap();
        capture(&mut process, &request(2), 4, START).unwrap();
        group(&mut process).unwrap();
        drop(process);
    }
    // The system may list a thread for a moment after it was joined.
    eventually("the end of all threads", || {
        (self::threads() == threads).then_some(())
    });
    let children = fs::read_to_string("/proc/thread-self/children").unwrap();
    assert_eq!(children, "");
}

fn threads() -> usize {
    fs::read_dir("/proc/self/task").unwrap().count()
}

/// Whether the process has ended, also if nobody has reaped it yet.
pub fn has_ended(process: &str) -> bool {
    match fs::read_to_string(format!("/proc/{process}/stat")) {
        Ok(stat) => stat.rsplit(") ").next().unwrap().starts_with(['Z', 'X']),
        Err(_) => true,
    }
}

#[test]
fn a_session_leaves_no_process_and_no_thread() {
    let bench = Bench::new();
    let status = start_recorder(&bench, bench.script()).wait().unwrap();
    assert!(status.success());
    let board = bench.board();
    assert!(!board.pulses_running && !board.acknowledgement_high);
}

#[test]
fn a_recorder_killed_at_any_step_leaves_safe_outputs_and_no_process() {
    let steps = [
        None,
        Some(Step::Open),
        Some(Step::StartAcquisition),
        Some(Step::StartTriggers),
        Some(Step::TakeImage {
            camera: Camera1,
            pulse: 3,
        }),
        Some(Step::RaiseAcknowledgement),
        Some(Step::StopTriggers),
        Some(Step::StopAcquisition),
        Some(Step::Close),
    ];
    let tests = steps.map(|step| std::thread::spawn(move || kill_recorder(step)));
    for test in tests {
        test.join().unwrap();
    }
}

/// Another recorder must not open the board while the process still ends.
#[test]
fn the_board_stays_locked_until_the_process_of_a_killed_recorder_has_ended() {
    let bench = Bench::new();
    let image = Step::TakeImage {
        camera: Camera1,
        pulse: 3,
    };
    // The recorder waits for this image, and the process ends itself only after a while.
    let script = Script {
        faults: vec![PlannedFault::new(image, Fault::Hang)],
        board_is_shared: true,
        ..bench.script()
    };
    let mut recorder = start_recorder(&bench, script.clone());
    bench.wait_for_board("the image", |board| board.has_begun(image));
    let process = fs::read_to_string(bench.path("process")).unwrap();
    recorder.kill().unwrap();
    recorder.wait().unwrap();
    let start = || {
        let program = simulated(script.clone());
        Supervisor::new(program, &bench.path("device"), long_limits())
    };
    assert!(start().unwrap_err().is_in_use());
    assert!(!has_ended(&process));
    let _supervisor = eventually("the end of the lock", || start().ok());
    assert!(!bench.board().pulses_running);
}

/// Nothing is sent while the cameras are open and idle, so only the missing sign of
/// life shows it.
#[test]
fn a_recorder_that_is_stopped_as_a_whole_ends_the_process() {
    let bench = Bench::new();
    let slow = Fault::Slow(Duration::from_millis(300));
    let mut recorder = start_recorder(
        &bench,
        Script {
            faults: vec![PlannedFault::new(Step::Open, slow)],
            ..bench.script()
        },
    );
    bench.wait_for_board("the opening", |board| board.has_begun(Step::Open));
    let id = Pid::from_raw(recorder.id().try_into().unwrap()).unwrap();
    kill_process(id, Signal::STOP).unwrap();
    let process = fs::read_to_string(bench.path("process")).unwrap();
    let stopped = Instant::now();
    eventually("the end of the camera process", || {
        has_ended(&process).then_some(())
    });
    assert!(stopped.elapsed() < READING_LIMIT + ENDING_LIMIT + PATIENCE / 3);
    assert!(bench.board().is_safe() && bench.board().closed);
    recorder.kill().unwrap();
    recorder.wait().unwrap();
}

fn kill_recorder(step: Option<Step>) {
    let bench = Bench::new();
    let slow = Fault::Slow(Duration::from_millis(300));
    let mut recorder = start_recorder(
        &bench,
        Script {
            pace: Pace::RealTime,
            // Before the first step, opening gives the time to be killed.
            faults: vec![PlannedFault::new(step.unwrap_or(Step::Open), slow)],
            ..bench.script()
        },
    );
    let process = eventually("the start of the camera process", || {
        fs::read_to_string(bench.path("process")).ok()
    });
    if let Some(step) = step {
        bench.wait_for_board("the step", |board| board.has_begun(step));
    }
    // SIGKILL, so the recorder can do nothing about it.
    recorder.kill().unwrap();
    recorder.wait().unwrap();
    let killed = Instant::now();
    eventually("the end of the camera process", || {
        has_ended(&process).then_some(())
    });
    assert!(killed.elapsed() < ENDING_LIMIT + PATIENCE / 3);
    let board = bench.board();
    assert!(!board.pulses_running, "{step:?}: {board:?}");
    assert!(!board.acknowledgement_high, "{step:?}: {board:?}");
}
