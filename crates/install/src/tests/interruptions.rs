//! Something happens in the middle of a change.

use std::{env, os::unix::process::ExitStatusExt};

use rustix::process::{Signal, getpid, kill_process};

use super::*;

const HOME: &str = "CAM_RECORDER_CRASH_HOME";
const NUMBER: &str = "CAM_RECORDER_CRASH_NUMBER";
const CHANGE: &str = "CAM_RECORDER_CRASH_CHANGE";

/// Each change with the scene before it.
const CHANGES: [&str; 3] = ["first", "update", "uninstall"];

fn scene_before(change: &str) -> Scene {
    let scene = match change {
        "first" => Scene::new(),
        _ => Scene::with_old(),
    };
    scene.release(NEW);
    fs::write(scene.path(".bashrc"), BASHRC).unwrap();
    if change != "first" {
        let options = shell_options(true);
        let release = scene.release(OLD);
        scene.installation().install(&release, &options).unwrap();
    }
    scene
}

/// The startup file of the person before the first installation.
const BASHRC: &str = "alias ll='ls -l'";

fn shell_options(completion: bool) -> Options {
    let setup = ShellSetup {
        shell: Shell::Bash,
        completion,
        search_path: true,
    };
    Options {
        channel: Some(if completion {
            Channel::Stable
        } else {
            Channel::Main
        }),
        shells: vec![setup],
        ..Options::default()
    }
}

fn make(change: &str, installation: &Installation, home: &Path) -> Result<Change, Error> {
    let release = home.join("releases").join(NEW);
    match change {
        "uninstall" => installation.uninstall(),
        _ => installation.install(&release, &shell_options(false)),
    }
}

/// The version before and after a complete change, or an empty text for none.
fn expected(change: &str) -> [&'static str; 2] {
    match change {
        "first" => ["", NEW],
        "update" => [OLD, NEW],
        _ => [OLD, ""],
    }
}

/// What the commands print, or an empty text if they are missing or lead
/// nowhere.
fn printed(scene: &Scene) -> [String; 2] {
    ["cam-recorder", "cam-recorder-viewer"].map(|name| {
        if scene.path("bin").join(name).exists() {
            let printed = scene.runs(name);
            printed
                .strip_prefix(&format!("{name} "))
                .unwrap()
                .to_owned()
        } else {
            String::new()
        }
    })
}

/// Everything in the installation and the names of the commands, also those
/// that lead nowhere.
fn everything(scene: &Scene) -> Vec<String> {
    let mut found = Vec::new();
    for directory in [
        "bin",
        "data/cam-recorder-install",
        "data/cam-recorder-install/versions",
    ] {
        let directory = scene.path(directory);
        if directory.exists() {
            let names = names(&directory).into_iter();
            found.extend(names.map(|name| format!("{}/{name}", directory.display())));
        }
    }
    for file in [".bashrc", "data/cam-recorder-install/settings.json"] {
        found.extend(fs::read_to_string(scene.path(file)));
    }
    let unfinished = ".bashrc.cam-recorder-new";
    if scene.path(unfinished).exists() {
        found.push(unfinished.to_owned());
    }
    found
}

/// Looks at the commands after the change ended early.
fn check(scene: &Scene, change: &str, context: &str) {
    let allowed = expected(change);
    for found in printed(scene) {
        assert!(allowed.contains(&&*found), "{context}: {found:?}");
    }
}

fn check_and_repeat(scene: &Scene, change: &str, context: &str) {
    check(scene, change, context);
    match make(change, &scene.installation(), scene.home.path()) {
        Ok(_) => {}
        Err(Error::NotInstalled(_)) if change == "uninstall" => {}
        Err(error) => panic!("{context}: the next attempt failed: {error}"),
    }
    assert_eq!(printed(scene), [expected(change)[1]; 2], "{context}");
    if change != "uninstall" {
        assert_eq!(scene.versions().len(), 1, "{context}");
        let status = scene.installation().status().unwrap();
        assert_eq!(status.channel, Some(Channel::Main), "{context}");
        let state = status.shells[0].2.as_ref().unwrap();
        assert_eq!(*state, BlockState::Intact, "{context}");
    } else {
        assert_eq!(everything(scene), [BASHRC], "{context}");
    }
}

fn check_and_uninstall(scene: &Scene, change: &str, context: &str) {
    check(scene, change, context);
    let had_none = printed(scene).iter().all(String::is_empty);
    match scene.installation().uninstall() {
        // An interrupted attempt can have removed them, which nobody remembers.
        Ok(change) if had_none => {
            let is_expected = |note: &String| note.contains("had no command");
            assert!(change.notes.iter().all(is_expected), "{context}");
        }
        Ok(change) => assert_eq!(change.notes, [""; 0], "{context}"),
        Err(Error::NotInstalled(_)) => {}
        Err(error) => panic!("{context}: {error}"),
    }
    assert_eq!(everything(scene), [BASHRC], "{context}");
    assert!(!scene.root().exists(), "{context}");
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
            // The operator either tries it again or removes everything.
            let is_complete = [check_and_repeat, check_and_uninstall].map(|check| {
                let scene = scene_before(change);
                let is_complete = kill_at(&scene, change, number);
                check(&scene, change, &format!("{change} killed at {number}"));
                is_complete
            });
            if is_complete[0] {
                assert!(number > 10, "{change} has more steps than {number}");
                break;
            }
        }
    }
}

/// Returns whether the change was complete before the step with this number.
fn kill_at(scene: &Scene, change: &str, number: usize) -> bool {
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
    if !output.status.success() {
        let signal = output.status.signal();
        assert_eq!(signal, Some(Signal::KILL.as_raw()), "{output:?}");
    }
    output.status.success()
}

/// Fails each change of the disk once, as a full disk does.
#[test]
fn a_failed_step_is_reported_and_leaves_everything_or_a_working_version() {
    for change in CHANGES {
        for number in 0.. {
            let scene = scene_before(change);
            let before = everything(&scene);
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
                assert!(number > 10, "{change} has more steps than {number}");
                break;
            }
            match result {
                // Only what comes after the switch may fail without an error. What
                // failed while cleaning up at first can have worked at the end.
                Ok(done) => {
                    let is_told = |note: &String| {
                        note.contains("not removed") || note.contains("was not set up")
                    };
                    let is_complete = if change == "uninstall" {
                        everything(&scene) == [BASHRC]
                    } else {
                        let status = scene.installation().status().unwrap();
                        let state = status.shells.first().map(|shell| &shell.2);
                        status.others.is_empty() && matches!(state, Some(Ok(BlockState::Intact)))
                    };
                    assert!(
                        done.notes.iter().any(is_told) || is_complete,
                        "{context}: {done:?}"
                    );
                }
                Err(Error::Incomplete { .. }) => {}
                Err(error) => assert_eq!(everything(&scene), before, "{context}: {error}"),
            }
            check_and_repeat(&scene, change, &context);
        }
    }
}

type Steps = Vec<(Step, PathBuf)>;

/// The steps of a change that nothing interrupts.
fn steps_of(scene: &Scene, change: &str) -> Steps {
    let steps = Arc::new(Mutex::new(Steps::new()));
    let gate: Gate = Arc::new({
        let steps = steps.clone();
        move |step, path: &Path| {
            steps.lock().unwrap().push((step, path.to_owned()));
            Ok(())
        }
    });
    let home = scene.home.path();
    make(change, &Scene::with_gate(home, gate), home).unwrap();
    let steps = steps.lock().unwrap();
    steps.clone()
}

/// A power failure can lose everything that was not synced, so all of it has to
/// be synced before anything leads there.
#[test]
fn everything_is_synced_before_it_is_used() {
    for change in ["first", "update"] {
        let scene = scene_before(change);
        let steps = steps_of(&scene, change);
        let switch = steps
            .iter()
            .position(|(step, path)| *step == Step::Rename && path.ends_with("current"))
            .unwrap();
        let mut created = 0;
        for (at, (step, path)) in steps[..switch].iter().enumerate() {
            let later = &steps[at + 1..switch];
            let synced = |step, path: &Path| later.contains(&(step, path.to_owned()));
            let parent = path.parent().unwrap();
            let shown = format!("{change}: {}", path.display());
            match step {
                // Has no content, and the switch syncs its directory.
                Step::CreateFile if path.ends_with("lock") => {}
                Step::CreateFile => {
                    created += 1;
                    assert!(synced(Step::SyncFile, path), "{shown}");
                    assert!(synced(Step::SyncDirectory, parent), "{shown}");
                    // A directory with programs but without a manifest would
                    // belong to nobody.
                    if path.ends_with(MANIFEST) {
                        let is_file = |(step, _): &&(Step, PathBuf)| *step == Step::CreateFile;
                        let next = later.iter().position(|step| is_file(&step)).unwrap();
                        let sync = (Step::SyncDirectory, parent.to_owned());
                        assert!(later[..next].contains(&sync), "{shown}");
                    }
                }
                // Otherwise a power failure could keep the permissions of a complete
                // file, but not its content.
                Step::Complete => {
                    let before = steps[..at].iter().rfind(|(_, found)| found == path);
                    assert_eq!(before.unwrap().0, Step::SyncFile, "{shown}");
                    assert!(synced(Step::SyncFile, path), "{shown}");
                }
                // The link that the switch renames is synced with it.
                Step::CreateLink if parent == scene.root() => {}
                Step::CreateLink | Step::Rename | Step::CreateDirectory => {
                    assert!(synced(Step::SyncDirectory, parent), "{shown}");
                }
                _ => {}
            }
        }
        // Two programs, the manifest and the settings.
        assert_eq!(created, 4);
        assert_eq!(steps[switch + 1], (Step::SyncDirectory, scene.root()));
        // Also for directories that exist, because an installer that was killed
        // may have created them.
        for directory in [scene.path("data"), scene.home.path().to_owned()] {
            assert!(steps[..switch].contains(&(Step::SyncDirectory, directory)));
        }
    }
}

/// Otherwise a power failure could bring back a link to deleted files.
#[test]
fn a_version_is_deleted_after_the_links_to_it_are_gone_for_good() {
    for change in ["update", "uninstall"] {
        let scene = scene_before(change);
        let steps = steps_of(&scene, change);
        let versions = scene.root().join("versions");
        let first_deleted = steps
            .iter()
            .position(|(step, path)| *step == Step::Remove && path.starts_with(&versions))
            .unwrap();
        let (before, after) = steps.split_at(first_deleted);
        for directory in [scene.root(), scene.path("bin")] {
            let is_change = |(step, path): &(Step, PathBuf)| {
                matches!(step, Step::Rename | Step::Remove | Step::CreateLink)
                    && path.parent() == Some(&directory)
            };
            let sync = (Step::SyncDirectory, directory.clone());
            let last = before.iter().rposition(is_change);
            let synced = before.iter().rposition(|step| *step == sync);
            assert!(last < synced, "{change}: {}", directory.display());
        }
        let manifest = after
            .iter()
            .position(|(step, path)| *step == Step::Remove && path.ends_with(MANIFEST));
        let program = after
            .iter()
            .rposition(|(step, path)| *step == Step::Remove && path.ends_with("cam-recorder"));
        assert!(program < manifest, "{change}: the manifest comes last");
    }
}

/// Otherwise a power failure could leave a version whose commands nobody knows.
#[test]
fn the_settings_are_removed_after_the_versions_are_gone_for_good() {
    let scene = scene_before("uninstall");
    let steps = steps_of(&scene, "uninstall");
    let versions = scene.root().join("versions");
    let position = |wanted: &(Step, PathBuf)| steps.iter().position(|step| step == wanted);
    let last = |wanted: &(Step, PathBuf)| steps.iter().rposition(|step| step == wanted);
    let removed = steps
        .iter()
        .rposition(|(step, path)| *step == Step::Remove && path.starts_with(&versions));
    let settings = position(&(Step::Remove, scene.root().join("settings.json"))).unwrap();
    let is_between = |at: Option<usize>| at.is_some_and(|at| at < settings);
    let version = steps
        .iter()
        .rposition(|(step, path)| *step == Step::Remove && path.parent() == Some(&versions));
    let synced = last(&(Step::SyncDirectory, versions));
    assert!(is_between(synced) && synced > version);
    let between = &steps[removed.unwrap()..settings];
    assert!(between.contains(&(Step::SyncDirectory, scene.root())));
}

/// The link is new, but a power failure may bring the old one back.
#[test]
fn the_old_version_stays_if_the_switch_was_not_synced() {
    let scene = Scene::with_old();
    let old = scene.active();
    let (root, home) = (scene.root(), scene.home.path());
    let is_switched = {
        let (root, old) = (root.clone(), old.clone());
        move |step, path: &Path| {
            let active = root.join("current").canonicalize().unwrap();
            step == Step::SyncDirectory && path == root && active != old
        }
    };
    let gate = gate_when(is_switched, || Err(io::ErrorKind::StorageFull.into()));
    let release = scene.release(NEW);
    let error = Scene::with_gate(home, gate)
        .install(&release, &Options::default())
        .unwrap_err();
    assert!(error.to_string().contains("power failure"), "{error}");
    scene.assert_runs(NEW);

    fs::remove_file(root.join("current")).unwrap();
    symlink(old.strip_prefix(&root).unwrap(), root.join("current")).unwrap();
    scene.assert_runs(OLD);
    let installation = scene.installation();
    let status = installation.status().unwrap();
    assert!(status.active.unwrap().manifest.is_ok());
    installation.install(&release, &Options::default()).unwrap();
    scene.assert_runs(NEW);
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
        error.to_string().contains("has no symbolic links"),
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
                    other.uninstall(),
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
    assert_eq!(*refused.lock().unwrap(), 4);
    scene.assert_runs(NEW);
}

/// What another installer is just writing looks like something of somebody else.
#[test]
fn nothing_is_judged_while_another_installer_works() {
    let scene = Scene::with_old();
    let lock = fs::File::open(scene.root().join("lock")).unwrap();
    lock.lock().unwrap();
    for name in ["settings.json.cam-recorder-new", "current.new"] {
        fs::write(scene.root().join(name), "{").unwrap();
    }
    for result in [
        scene
            .installation()
            .install(&scene.release(NEW), &Options::default()),
        scene.installation().uninstall(),
    ] {
        assert!(matches!(result, Err(Error::Busy(_))), "{result:?}");
    }
}

/// Nobody but the settings knows where the commands of the first attempt are.
#[test]
fn a_failed_attempt_after_an_interrupted_one_leaves_no_commands() {
    let scene = Scene::new();
    let options = Options {
        commands: Some(scene.path("own")),
        ..Options::default()
    };
    // From the switch on nothing works, as after a kill.
    let is_ended = Mutex::new(false);
    let gate: Gate = Arc::new(move |step, path: &Path| {
        let mut is_ended = is_ended.lock().unwrap();
        *is_ended |= step == Step::Rename && path.ends_with("current");
        if *is_ended {
            return Err(io::ErrorKind::StorageFull.into());
        }
        Ok(())
    });
    Scene::with_gate(scene.home.path(), gate)
        .install(&scene.release(NEW), &options)
        .unwrap_err();
    assert_eq!(names(&scene.path("own")).len(), 2);

    let release = scene.release(NEW);
    write_program(&release.join("cam-recorder"), "#!/bin/sh\nexit 1\n");
    write_manifest(&release, NEW, &["cam-recorder", "cam-recorder-viewer"]);
    let installation = scene.installation();
    installation
        .install(&release, &Options::default())
        .unwrap_err();
    // All of it is as before, so that the end of the installation finds it.
    assert_eq!(names(&scene.path("own")).len(), 2);
    assert_eq!(installation.uninstall().unwrap().notes, [""; 0]);
    assert_eq!(names(&scene.path("own")), [""; 0]);
    assert!(!scene.root().exists());
}

/// Otherwise the next installation would take the directory for one that is on a
/// disk that is not mounted.
#[test]
fn a_directory_for_the_commands_exists_before_a_version_is_complete() {
    let scene = scene_before("first");
    let steps = steps_of(&scene, "first");
    let position = |wanted: &dyn Fn(&(Step, PathBuf)) -> bool| steps.iter().position(wanted);
    let bin = (Step::CreateDirectory, scene.path("bin"));
    let created = position(&|step| *step == bin).unwrap();
    let versions = scene.root().join("versions");
    let is_complete =
        |(step, path): &(Step, PathBuf)| *step == Step::Rename && path.parent() == Some(&versions);
    assert!(created < position(&is_complete).unwrap());
}

/// Otherwise a power failure could bring back commands that nobody knows.
#[test]
fn commands_of_a_failed_installation_are_gone_for_good_before_the_settings() {
    let scene = scene_before("first");
    let steps = Arc::new(Mutex::new(Steps::new()));
    let gate: Gate = Arc::new({
        let steps = steps.clone();
        move |step, path: &Path| {
            steps.lock().unwrap().push((step, path.to_owned()));
            if step == Step::Rename && path.ends_with("current") {
                return Err(io::ErrorKind::StorageFull.into());
            }
            Ok(())
        }
    });
    let home = scene.home.path();
    make("first", &Scene::with_gate(home, gate), home).unwrap_err();
    let steps = steps.lock().unwrap();
    let last = |step, path: &Path| {
        steps
            .iter()
            .rposition(|found| *found == (step, path.into()))
    };
    let bin = scene.path("bin");
    let removed = last(Step::Remove, &bin.join("cam-recorder-viewer")).unwrap();
    let synced = last(Step::SyncDirectory, &bin).unwrap();
    let settings = last(Step::Remove, &scene.root().join("settings.json")).unwrap();
    assert!(removed < synced && synced < settings);
}
