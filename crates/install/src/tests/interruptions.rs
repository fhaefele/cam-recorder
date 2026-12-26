//! Something happens in the middle of a change.

use std::{env, os::unix::process::ExitStatusExt};

use rustix::process::{Signal, getpid, kill_process};

use super::*;

const HOME: &str = "CAM_RECORDER_CRASH_HOME";
const NUMBER: &str = "CAM_RECORDER_CRASH_NUMBER";
const CHANGE: &str = "CAM_RECORDER_CRASH_CHANGE";

const REPLACE_PYTHON: Options = Options {
    camera_program: None,
    without_camera_program: false,
    replace_python: true,
};

/// Each change with the scene before it.
const CHANGES: [&str; 6] = [
    "first", "update", "rollback", "takeover", "python", "remove",
];

fn scene_before(change: &str) -> Scene {
    let scene = Scene::new();
    let install = |version| {
        let release = scene.release(version);
        scene
            .installation()
            .install(&release, &REPLACE_PYTHON)
            .unwrap();
    };
    match change {
        "first" => {}
        "update" => install(OLD),
        "rollback" => {
            install(NEW);
            install(OLD);
        }
        "takeover" => {
            scene.python();
        }
        _ => {
            scene.python();
            install(OLD);
        }
    }
    scene.release(NEW);
    scene
}

fn make(change: &str, installation: &Installation, home: &Path) -> Result<Change, Error> {
    let release = home.join("releases").join(NEW);
    match change {
        "rollback" => installation.roll_back(),
        "python" => installation.use_python(),
        "remove" => installation.remove(),
        _ => installation.install(&release, &REPLACE_PYTHON),
    }
}

/// What a command may print after an interrupted change, and what it must print
/// after a complete one. An empty text means that there is no command.
fn expected(change: &str, name: &str) -> (Vec<String>, String) {
    let (before, after) = match change {
        "first" => ("", NEW),
        "update" | "rollback" => (OLD, NEW),
        "takeover" => ("Python", NEW),
        _ => (OLD, "Python"),
    };
    let text = |version: &str| match version {
        "" | "Python" => version.to_owned(),
        version => format!("{name} {version}"),
    };
    (vec![text(before), text(after)], text(after))
}

fn printed(scene: &Scene, name: &str) -> String {
    let exists = scene.path("bin").join(name).exists();
    if exists {
        scene.runs(name)
    } else {
        String::new()
    }
}

/// Looks at the commands after the change ended early, then repeats it.
fn check_and_repeat(scene: &Scene, change: &str, context: &str) {
    for name in ["cam-recorder", "cam-recorder-viewer"] {
        let found = printed(scene, name);
        let (allowed, _) = expected(change, name);
        assert!(allowed.contains(&found), "{context}: {name} is {found:?}");
    }
    // A rollback that was complete would go back again.
    if change != "rollback" || !printed(scene, "cam-recorder").contains(NEW) {
        match make(change, &scene.installation(), scene.home.path()) {
            Ok(_) => {}
            Err(Error::NotInstalled) if change == "remove" => {}
            Err(error) => panic!("{context}: the next attempt failed: {error}"),
        }
    }
    for name in ["cam-recorder", "cam-recorder-viewer"] {
        assert_eq!(printed(scene, name), expected(change, name).1, "{context}");
    }
    if change == "remove" {
        assert!(!scene.root().join("versions").exists(), "{context}");
    } else {
        let status = scene.installation().status().unwrap();
        assert!(status.active.unwrap().manifest.is_ok(), "{context}");
    }
}

/// Kills the installer before each change of the disk.
///
/// The process is this test again, told by its environment what to do.
#[test]
fn a_killed_installer_leaves_a_working_version() {
    if let Ok(change) = env::var(CHANGE) {
        let home = PathBuf::from(env::var_os(HOME).unwrap());
        let gate = gate_at(env::var(NUMBER).unwrap().parse().unwrap(), || {
            kill_process(getpid(), Signal::KILL)?;
            unreachable!("the process was killed");
        });
        make(&change, &Scene::with_gate(&home, gate), &home).unwrap();
        return;
    }
    for change in CHANGES {
        for number in 0.. {
            let scene = scene_before(change);
            let output = Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::interruptions::a_killed_installer_leaves_a_working_version",
                ])
                .env(HOME, scene.home.path())
                .env(NUMBER, number.to_string())
                .env(CHANGE, change)
                .output()
                .unwrap();
            if output.status.success() {
                assert!(number > 2, "{change} has more steps than {number}");
                break;
            }
            let signal = output.status.signal();
            assert_eq!(signal, Some(Signal::KILL.as_raw()), "{output:?}");
            check_and_repeat(&scene, change, &format!("{change} killed at {number}"));
        }
    }
}

/// Fails each change of the disk once, as a full disk does.
#[test]
fn a_failed_step_leaves_a_working_version_and_is_reported() {
    for change in CHANGES {
        for number in 0.. {
            let scene = scene_before(change);
            let hit = Arc::new(Mutex::new(false));
            let gate = gate_at(number, {
                let hit = hit.clone();
                move || {
                    *hit.lock().unwrap() = true;
                    Err(io::ErrorKind::StorageFull.into())
                }
            });
            let installation = Scene::with_gate(scene.home.path(), gate);
            let context = format!("{change} failed at {number}");
            let result = make(change, &installation, scene.home.path());
            if !*hit.lock().unwrap() {
                result.unwrap();
                break;
            }
            match result {
                // Only cleaning up afterwards may fail without an error.
                Ok(done) => assert!(
                    done.notes.iter().any(|note| note.contains("not removed")),
                    "{context}: {done:?}"
                ),
                Err(Error::Incomplete { .. }) => {}
                Err(error) => {
                    for name in ["cam-recorder", "cam-recorder-viewer"] {
                        let before = &expected(change, name).0[0];
                        assert_eq!(&printed(&scene, name), before, "{context}: {error}");
                    }
                }
            }
            check_and_repeat(&scene, change, &context);
        }
    }
}

/// A power failure can lose everything that was not synced, so all of it has to
/// be synced before anything leads there.
#[test]
fn everything_is_synced_before_it_is_used() {
    let scene = scene_before("update");
    let steps = Arc::new(Mutex::new(Vec::new()));
    let gate: Gate = Arc::new({
        let steps = steps.clone();
        move |step, path: &Path| {
            steps.lock().unwrap().push((step, path.to_owned()));
            Ok(())
        }
    });
    make(
        "update",
        &Scene::with_gate(scene.home.path(), gate),
        scene.home.path(),
    )
    .unwrap();
    let steps = steps.lock().unwrap();
    let switch = steps
        .iter()
        .position(|(step, path)| *step == Step::Rename && path.ends_with("current"))
        .unwrap();
    let mut created = 0;
    for (at, (step, path)) in steps[..switch].iter().enumerate() {
        let later = &steps[at + 1..switch];
        let synced = |step, path: &Path| later.contains(&(step, path.to_owned()));
        let parent = path.parent().unwrap();
        match step {
            Step::CreateFile => {
                created += 1;
                assert!(synced(Step::SyncFile, path), "{}", path.display());
                assert!(synced(Step::SyncDirectory, parent), "{}", path.display());
            }
            // The link that the switch renames is synced with it.
            Step::CreateLink if parent == scene.root() => {}
            Step::CreateLink | Step::Rename => {
                assert!(synced(Step::SyncDirectory, parent), "{}", path.display());
            }
            _ => {}
        }
    }
    assert_eq!(created, 3, "two programs and the manifest");
    assert_eq!(steps[switch + 1], (Step::SyncDirectory, scene.root()));
}

#[test]
fn a_file_system_without_symbolic_links_is_named() {
    let scene = Scene::new();
    let gate: Gate = Arc::new(|step, _: &Path| match step {
        Step::CreateLink => Err(io::ErrorKind::PermissionDenied.into()),
        _ => Ok(()),
    });
    let error = Scene::with_gate(scene.home.path(), gate)
        .install(&scene.release(NEW), &Options::default())
        .unwrap_err();
    assert!(
        error.to_string().contains("without symbolic links"),
        "{error}"
    );
    assert!(names(&scene.path("bin")).is_empty());
}

#[test]
fn a_second_installation_at_the_same_time_is_refused() {
    let scene = Scene::with_old();
    let release = scene.release(NEW);
    let refused = Arc::new(Mutex::new(0));
    let gate: Gate = Arc::new({
        let (home, release, refused) = (
            scene.home.path().to_owned(),
            release.clone(),
            refused.clone(),
        );
        move |step, _: &Path| {
            if step == Step::Rename {
                let other = Scene::at(&home);
                for result in [
                    other.install(&release, &Options::default()),
                    other.roll_back(),
                    other.remove(),
                ] {
                    assert!(matches!(result, Err(Error::Busy(_))), "{result:?}");
                    *refused.lock().unwrap() += 1;
                }
            }
            Ok(())
        }
    });
    Scene::with_gate(scene.home.path(), gate)
        .install(&release, &Options::default())
        .unwrap();
    assert_eq!(*refused.lock().unwrap(), 6);
    scene.assert_runs(NEW);
}
