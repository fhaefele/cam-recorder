use std::{
    env, fs,
    os::unix::{fs::MetadataExt as _, process::ExitStatusExt as _},
    process::Command,
};

use rustix::process::{Signal, getpid, kill_process};

use super::*;

const ROOT: &str = "CAM_RECORDER_CRASH_ROOT";
const STEP: &str = "CAM_RECORDER_CRASH_STEP";

/// Kills a recording process before every step and looks at what it left.
///
/// The process is this test again, told by its environment what to do.
#[test]
fn a_killed_process_leaves_complete_recordings_or_temporary_names() {
    if let (Ok(root), Ok(step)) = (env::var(ROOT), env::var(STEP)) {
        let root = PathBuf::from(root);
        let (gate, _) = gate_at(step.parse().unwrap(), false, |_, _| {
            kill_process(getpid(), Signal::KILL)?;
            unreachable!("the process was killed");
        });
        record(&root.join("data/recordings"), &gate, || {
            fs::write(root.join("written"), "").unwrap();
        });
        return;
    }
    let mut published_twice = 0;
    for step in 0.. {
        let scene = Scene::new();
        let output = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::crashes::a_killed_process_leaves_complete_recordings_or_temporary_names",
            ])
            .env(ROOT, scene.root())
            .env(STEP, step.to_string())
            .output()
            .unwrap();
        if output.status.success() {
            assert!(step > 30, "the session has more steps than that");
            break;
        }
        assert_eq!(
            output.status.signal(),
            Some(Signal::KILL.as_raw()),
            "{output:?}"
        );
        published_twice += usize::from(check_remains(&scene, step));
    }
    assert!(
        published_twice > 0,
        "the time between link and removal was tested"
    );
}

/// Returns whether the finished recording has both names.
fn check_remains(scene: &Scene, step: usize) -> bool {
    scene.assert_elsewhere_untouched(&format!("step {step}"));
    let recordings = scene.recordings();
    if recordings.exists() {
        for name in names(&recordings) {
            assert!(
                name == RUN || name.starts_with(".cam-recorder-check-"),
                "{name}"
            );
        }
    }
    let run = scene.run();
    let found = if run.exists() {
        names(&run)
    } else {
        BTreeSet::new()
    };
    let read = |name: &str| fs::read(run.join(name)).unwrap();
    for name in &found {
        match &**name {
            "effective-session.toml" => assert_eq!(read(name), SETTINGS[0].as_bytes()),
            "effective-session-0001.toml" => assert_eq!(read(name), SETTINGS[1].as_bytes()),
            "finished.h5" => assert_eq!(read(name), FINISHED),
            "runtime.jsonl"
            | "effective-session.toml.incomplete"
            | "effective-session-0001.toml.incomplete"
            | "finished.incomplete.h5"
            | "unfinished.incomplete.h5" => {}
            _ => panic!("{name} remains after step {step}"),
        }
    }
    let [published, incomplete] =
        ["finished.h5", "finished.incomplete.h5"].map(|name| found.contains(name));
    if scene.root().join("written").exists() {
        let name = if published {
            "finished.h5"
        } else {
            "finished.incomplete.h5"
        };
        assert_eq!(read(name), FINISHED, "step {step}");
    }
    if published && incomplete {
        let inode = |name: &str| fs::metadata(run.join(name)).unwrap().ino();
        assert_eq!(inode("finished.h5"), inode("finished.incomplete.h5"));
    }

    // The next run neither uses nor changes any of it.
    let next = RunDirectory::create(&recordings, start() + Duration::from_secs(1)).unwrap();
    assert!(names(next.path()).is_empty());
    if run.exists() {
        assert_eq!(names(&run), found);
        assert!(RunDirectory::create(&recordings, start()).is_err());
        assert_eq!(names(&run), found);
    }
    published && incomplete
}
