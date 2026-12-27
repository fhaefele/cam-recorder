//! The recorder or its camera process is killed, and only the files are left.
//!
//! This test program starts itself again as the recorder.

use std::{
    env, fs,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use cam_recorder_camera_simulation::{Board, Step};
use cam_recorder_events::EventBody;
use cam_recorder_run_report::{Outcome, RequestState, RunReport};

use crate::rig::{Operator, PATIENCE, Setup, assert_images};

const DIRECTORY: &str = "SYNTHETIC_RECORDER_DIRECTORY";

/// Asks for one recording after the other until the session ends.
fn record_forever(operator: &Operator) {
    loop {
        let event = operator.wait_until("a state", |body| {
            matches!(
                body,
                EventBody::Lifecycle(_) | EventBody::ShutdownRequested(_)
            )
        });
        match event.body {
            EventBody::Lifecycle(event) if event.state.as_str() == "armed" => operator.press(),
            EventBody::Lifecycle(_) => {}
            _ => return,
        }
    }
}

#[test]
#[ignore = "another test starts this as a recorder"]
fn is_started_as_a_recorder() {
    if let Some(directory) = env::var_os(DIRECTORY) {
        Setup::default().run_in(Path::new(&directory), record_forever);
    }
}

#[test]
fn a_killed_recorder_leaves_safe_outputs_and_no_wrong_recording() {
    let mut valid = 0;
    for delay in [120, 330, 610, 1120, 1480, 2075] {
        let root = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(root.path()).unwrap();
        let mut recorder = Command::new(env::current_exe().unwrap())
            .args(["--exact", "kills::is_started_as_a_recorder", "--ignored"])
            .env(DIRECTORY, &base)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        thread::sleep(Duration::from_millis(delay));
        recorder.kill().unwrap();
        recorder.wait().unwrap();

        // The camera process notices it and makes the outputs safe.
        let give_up = Instant::now() + PATIENCE;
        let board = base.join("board");
        while board.exists() {
            let board = Board::read(&board).unwrap();
            if board.is_safe() && (board.closed || !board.has_begun(Step::Open)) {
                break;
            }
            assert!(Instant::now() < give_up, "{board:?}");
            thread::sleep(Duration::from_millis(5));
        }
        let Ok(mut runs) = fs::read_dir(base.join("takes")) else {
            continue;
        };
        let Some(run) = runs.next() else { continue };
        let run = run.unwrap().path();
        let report = RunReport::new(&run);
        // The log ends early, and that is all that can be said against it.
        assert_eq!(report.outcome(), Outcome::Unknown, "{}", report.text());
        assert!(!report.has_errors(), "{}", report.text());
        valid += report.count(RequestState::Valid);
        for file in fs::read_dir(&run).unwrap() {
            let path = file.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap();
            if name.ends_with(".h5") && !name.ends_with(".incomplete.h5") {
                assert_images(&path);
            }
        }
    }
    assert!(valid > 0, "no recording was finished before a kill");
}

#[test]
fn a_camera_process_that_is_killed_at_any_moment_leaves_no_wrong_recording() {
    for delay in [3, 40, 95, 160, 240, 415, 1030, 1210] {
        let done = Setup::default().run(move |operator| {
            let id = operator.camera_process.to_string();
            let killing = thread::spawn(move || {
                thread::sleep(Duration::from_millis(delay));
                Command::new("kill").args(["-KILL", &id]).status().unwrap()
            });
            record_forever(operator);
            assert!(killing.join().unwrap().success());
        });
        done.assert_sound();
        assert_eq!(done.count("shutdown-requested"), 1);
        assert!(done.outcome.problem.is_some());
        assert_eq!(done.report.outcome(), Outcome::Explained);
    }
}
