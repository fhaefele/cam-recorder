//! Programs that run while their installation changes.

use std::{
    env,
    process::{Child, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use rustix::process::{DumpableBehavior, set_dumpable_behavior};

use super::*;

const READY: &str = "CAM_RECORDER_READY";
const HIDDEN: &str = "CAM_RECORDER_HIDDEN";
const HOME: &str = "CAM_RECORDER_RUNNING_HOME";

/// Not a test of its own. The others start it as a recorder, which creates the
/// file that `READY` names and runs until it is killed.
#[test]
fn stay() {
    let Some(ready) = env::var_os(READY) else {
        return;
    };
    if env::var_os(HIDDEN).is_some() {
        keep_version_in_use();
        // Does not give the version up, and does not count this program.
        let home = PathBuf::from(env::var_os(HOME).unwrap());
        let status = Scene::at(&home).status().unwrap();
        assert_eq!(status.hidden, [""; 0]);
        // As for a program with special rights, /proc hides what this one is.
        set_dumpable_behavior(DumpableBehavior::NotDumpable).unwrap();
    }
    fs::write(ready, "").unwrap();
    thread::sleep(Duration::from_secs(600));
}

pub(super) struct Recorder(Child);

impl Recorder {
    /// Starts a program in the directory of a version.
    pub fn start(version: &Path, is_hidden: bool) -> Self {
        // A script would run as the shell, so this is a real program.
        let program = version.join("cam-recorder-stay");
        fs::copy(env::current_exe().unwrap(), &program).unwrap();
        let ready = version.parent().unwrap().join("ready");
        let mut command = Command::new(&program);
        command
            .args(["--exact", "tests::running::stay"])
            .env(READY, &ready)
            .env(HOME, version.ancestors().nth(4).unwrap())
            .stdout(Stdio::null());
        if is_hidden {
            command.env(HIDDEN, "");
        }
        let mut recorder = loop {
            match command.spawn() {
                Ok(child) => break Self(child),
                Err(error) if error.kind() == io::ErrorKind::ExecutableFileBusy => {}
                Err(error) => panic!("{error}"),
            }
        };
        while !ready.exists() {
            assert!(recorder.0.try_wait().unwrap().is_none(), "it ended");
            thread::sleep(Duration::from_millis(5));
        }
        fs::remove_file(ready).unwrap();
        // So that nothing of somebody else is in the way of deleting it later.
        fs::remove_file(program).unwrap();
        recorder
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}

#[test]
fn a_running_recorder_keeps_its_version() {
    for is_hidden in [false, true] {
        let scene = Scene::with_old();
        let directory = scene.active();
        let old = scene.versions().remove(0);
        let recorder = Recorder::start(&directory, is_hidden);
        let process = recorder.0.id();
        let who = if is_hidden {
            "a program".to_owned()
        } else {
            format!("process {process}")
        };
        let installation = scene.installation();
        for version in [NEW, "1.2.0"] {
            let change = installation.install(&scene.release(version), &Options::default());
            let notes = change.unwrap().notes;
            let note = format!("{who} still runs {old}. The first installation after");
            assert!(notes.iter().any(|text| text.contains(&note)), "{notes:?}");
            assert!(directory.join("cam-recorder").exists());
        }
        scene.assert_runs("1.2.0");
        let error = installation.uninstall().unwrap_err();
        let known: &[u32] = if is_hidden { &[] } else { &[process] };
        assert!(matches!(&error, Error::Running { processes, hidden }
                if processes == known && hidden.is_empty() != is_hidden));
        // The operator learns which one it is, or how to find it.
        let status = installation.status().unwrap();
        assert_eq!(status.running.len(), known.len());
        assert_eq!(status.hidden.len(), usize::from(is_hidden));
        if is_hidden {
            let command = format!("`sudo fuser -v '{}'`", directory.display());
            assert!(error.to_string().contains(&command), "{error}");
            assert_eq!(status.hidden[0], old);
        }
        let others: Vec<_> = status.others.iter().map(|other| &other.directory).collect();
        assert_eq!(others, [&directory]);
        assert!(status.others[0].is_removable);
        let next = status.others[0].next_step();
        assert!(next.contains("has ended tries to remove it"), "{next}");
        scene.assert_runs("1.2.0");

        drop(recorder);
        installation
            .install(&scene.release("1.3.0"), &Options::default())
            .unwrap();
        assert!(!directory.exists());
        installation.uninstall().unwrap();
        assert!(!scene.root().exists());
    }
}

#[test]
fn a_recorder_that_starts_during_the_removal_keeps_its_version() {
    for is_hidden in [false, true] {
        let scene = Scene::with_old();
        let directory = scene.active();
        let recorder = Arc::new(Mutex::new(None));
        let gate = gate_when(|step, _| step == Step::Remove, {
            let (recorder, directory) = (recorder.clone(), directory.clone());
            move || {
                *recorder.lock().unwrap() = Some(Recorder::start(&directory, is_hidden));
                Ok(())
            }
        });
        let change = Scene::with_gate(scene.home.path(), gate).uninstall();
        let notes = change.unwrap().notes;
        assert!(notes[0].contains("still runs"), "{notes:?}");
        assert!(notes[1].contains("uninstall again"), "{notes:?}");
        assert!(directory.join("cam-recorder").exists());
        assert!(names(&scene.path("bin")).is_empty());

        *recorder.lock().unwrap() = None;
        // Nothing remembers that the commands were removed.
        let notes = scene.installation().uninstall().unwrap().notes;
        assert!(notes[0].contains("had no command"), "{notes:?}");
        assert_eq!(notes.len(), 1);
        assert!(!scene.root().exists());
    }
}

#[test]
fn a_version_that_cannot_be_locked_does_not_matter_to_its_program() {
    let scene = Scene::with_old();
    assert!(crate::running::lock_version(&scene.path("missing")).is_err());
    let version = scene.active();
    // Read-only, as for a program of another user.
    fs::set_permissions(&version, fs::Permissions::from_mode(0o555)).unwrap();
    assert!(crate::running::lock_version(&version).is_ok());
    fs::set_permissions(&version, fs::Permissions::from_mode(0o000)).unwrap();
    assert!(crate::running::lock_version(&version).is_err());
    fs::set_permissions(&version, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A process that is just being started has a copy of every handle.
#[test]
fn a_copy_of_the_handle_does_not_keep_a_version() {
    let scene = Scene::with_old();
    let lock = crate::running::lock_version(&scene.active()).unwrap();
    let _copy = lock.0.try_clone().unwrap();
    assert_eq!(scene.installation().status().unwrap().hidden.len(), 1);
    drop(lock);
    assert_eq!(scene.installation().status().unwrap().hidden, [""; 0]);
    assert_eq!(scene.installation().uninstall().unwrap().notes, [""; 0]);
}

/// Its files would be missing if somebody deleted them now.
#[test]
fn nobody_is_told_to_delete_a_damaged_version_that_still_runs() {
    for is_hidden in [false, true] {
        let scene = Scene::with_old();
        let directory = scene.active();
        let recorder = Recorder::start(&directory, is_hidden);
        fs::write(directory.join(MANIFEST), "{}").unwrap();
        let installation = scene.installation();
        let change = installation.install(&scene.release(NEW), &Options::default());
        let notes = change.unwrap().notes;
        let who = if is_hidden {
            "a program".to_owned()
        } else {
            format!("process {}", recorder.0.id())
        };
        let is_told = |note: &String| {
            note.starts_with(&format!("{who} still runs")) && note.contains("when it has ended")
        };
        assert!(notes.iter().any(is_told), "{notes:?}");
        let next = installation.status().unwrap().others[0].next_step();
        assert!(next.contains("Delete it when the program"), "{next}");

        drop(recorder);
        let next = installation.status().unwrap().others[0].next_step();
        assert!(next.contains("Delete it if you do not need it"), "{next}");
    }
}

/// Locks a version as an installer does that looks at it or deletes it.
fn hold(directory: &Path) -> disk::HeldLock {
    let lock = disk::HeldLock(ownership::open_directory(directory).unwrap());
    lock.0.lock().unwrap();
    lock
}

/// It can have been suspended while it looked.
#[test]
fn a_program_gets_its_lock_after_somebody_who_looks_for_long() {
    let scene = Scene::with_old();
    let directory = scene.active();
    let old = scene.versions().remove(0);
    let looking = hold(&directory);
    let _recorder = Recorder::start(&directory, true);
    thread::sleep(Duration::from_millis(300));
    drop(looking);
    // Longer than between two attempts.
    thread::sleep(Duration::from_secs(1));
    let change = scene
        .installation()
        .install(&scene.release(NEW), &Options::default());
    let notes = change.unwrap().notes;
    assert!(directory.join("cam-recorder").exists());
    assert!(notes.iter().any(|note| note.contains(&old)), "{notes:?}");
}

#[test]
fn a_replaced_manifest_does_not_end_the_lock_of_a_program() {
    let scene = Scene::with_old();
    let directory = scene.active();
    let recorder = Recorder::start(&directory, true);
    let copy = scene.path("copy");
    fs::copy(directory.join(MANIFEST), &copy).unwrap();
    fs::rename(&copy, directory.join(MANIFEST)).unwrap();
    let before = names(&directory);
    let installation = scene.installation();
    installation
        .install(&scene.release(NEW), &Options::default())
        .unwrap();
    assert_eq!(names(&directory), before);
    drop(recorder);
    installation
        .install(&scene.release("1.2.0"), &Options::default())
        .unwrap();
    assert!(!directory.exists());
}

/// Opening a named pipe would wait for a writer.
#[test]
fn a_named_pipe_stops_nothing() {
    let scene = Scene::with_old();
    let versions = scene.root().join("versions");
    let other = versions.join("1.0.0-aaaaaaaaaaaa-bbbbbbbbbbbb");
    fs::create_dir(&other).unwrap();
    let pipes = [
        other.join(MANIFEST),
        other.join("cam-recorder"),
        scene.active().join("cam-recorder-viewer"),
    ];
    fs::remove_file(&pipes[2]).unwrap();
    for pipe in &pipes {
        mkfifo(pipe);
    }
    let (sender, receiver) = mpsc::channel();
    let (release, installation) = (scene.release(NEW), scene.installation());
    thread::spawn(move || {
        let status = installation.status().unwrap();
        let change = installation.install(&release, &Options::default());
        sender
            .send((status, change, installation.uninstall()))
            .unwrap();
    });
    let result = receiver.recv_timeout(Duration::from_secs(20));
    let (status, change, end) = result.expect("something waits for the pipe");
    assert_eq!(status.others[0].directory, other);
    assert!(!status.others[0].is_removable);
    for change in [change, end] {
        let notes = change.unwrap().notes;
        let is_told = |note: &String| note.contains(&*other.to_string_lossy());
        assert!(notes.iter().any(is_told), "{notes:?}");
    }
    assert!(pipes.iter().all(|pipe| pipe.symlink_metadata().is_ok()));

    // In a place that is used, it stops the change.
    let scene = Scene::with_old();
    for name in [
        "lock",
        "settings.json",
        "settings.json.cam-recorder-new",
        "current.new",
    ] {
        let pipe = scene.root().join(name);
        let kept = scene.path("kept");
        let is_replaced = fs::rename(&pipe, &kept).is_ok();
        mkfifo(&pipe);
        let release = scene.release(NEW);
        let error = scene
            .installation()
            .install(&release, &Options::default())
            .unwrap_err();
        assert!(error.to_string().contains(name), "{error}");
        scene.assert_runs(OLD);
        fs::remove_file(&pipe).unwrap();
        if is_replaced {
            fs::rename(&kept, &pipe).unwrap();
        }
    }
}

fn mkfifo(path: &Path) {
    assert!(Command::new("mkfifo").arg(path).status().unwrap().success());
}

/// Somebody who looks at the versions at the same moment is no program.
#[test]
fn a_lock_for_a_moment_does_not_count_as_a_program() {
    let scene = Scene::with_old();
    let directory = scene.active();
    let hold = || hold(&directory);
    let release_soon = |lock| {
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            drop(lock);
        })
    };
    let looking = release_soon(hold());
    let status = scene.installation().status().unwrap();
    assert_eq!(status.hidden, [""; 0]);
    looking.join().unwrap();

    // An installer that deletes the version can take longer.
    let deleting = hold();
    let status = scene.installation().status().unwrap();
    assert_eq!(status.hidden, [""; 0]);
    drop(deleting);

    let looking = release_soon(hold());
    let change = scene.installation().uninstall().unwrap();
    assert_eq!(change.notes, [""; 0]);
    looking.join().unwrap();
}
