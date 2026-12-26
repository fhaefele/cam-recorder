//! Changes between versions that are installed.

use std::{
    env,
    process::{Child, Stdio},
    thread,
    time::Duration,
};

use super::*;

fn default() -> Options {
    Options::default()
}

#[test]
fn a_rollback_and_a_second_one_exchange_two_versions() {
    let scene = Scene::with_old();
    let installation = scene.installation();
    assert!(matches!(
        installation.roll_back(),
        Err(Error::NoPreviousVersion)
    ));
    scene.assert_runs(OLD);
    let update = installation.install(&scene.release(NEW), &default());
    let update = update.unwrap();
    scene.assert_runs(NEW);
    let back = installation.roll_back().unwrap();
    assert_eq!(
        (&back.active, &back.previous),
        (&update.previous, &update.active)
    );
    scene.assert_runs(OLD);
    let again = installation.roll_back().unwrap();
    assert_eq!(
        (again.active, again.previous),
        (update.active, update.previous)
    );
    scene.assert_runs(NEW);
}

#[test]
fn a_damaged_previous_version_is_not_activated() {
    let scene = Scene::with_old();
    let installation = scene.installation();
    let change = installation
        .install(&scene.release(NEW), &default())
        .unwrap();
    let previous = scene.root().join("versions").join(change.previous.unwrap());
    write_program(&previous.join("cam-recorder"), "#!/bin/sh\necho changed\n");
    let error = installation.roll_back().unwrap_err();
    assert!(
        error.to_string().contains("cam-recorder was changed"),
        "{error}"
    );
    scene.assert_runs(NEW);
    let status = installation.status().unwrap();
    assert!(status.active.unwrap().manifest.is_ok());
    assert!(status.previous.unwrap().manifest.is_err());
}

#[test]
fn a_changed_manifest_is_noticed() {
    let scene = Scene::with_old();
    let name = scene.versions().remove(0);
    let path = scene.root().join("versions").join(name).join(MANIFEST);
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, text.replace(&commit(OLD), &commit(NEW))).unwrap();
    let status = scene.installation().status().unwrap();
    let error = status.active.unwrap().manifest.unwrap_err();
    assert!(
        error.to_string().contains("manifest.json was changed"),
        "{error}"
    );
}

#[test]
fn installing_again_repairs_a_damaged_version() {
    let scene = Scene::with_old();
    let installation = scene.installation();
    let release = scene.release(NEW);
    let name = installation.install(&release, &default()).unwrap().active;
    let name = name.unwrap();
    let program = scene
        .root()
        .join("versions")
        .join(name)
        .join("cam-recorder");
    fs::remove_file(program).unwrap();
    installation.install(&release, &default()).unwrap();
    scene.assert_runs(NEW);
    let status = installation.status().unwrap();
    assert!(status.active.unwrap().manifest.is_ok());
    // The damaged one does not take the place of the version before it.
    installation.roll_back().unwrap();
    scene.assert_runs(OLD);
}

#[test]
fn an_update_keeps_two_versions() {
    let scene = Scene::with_old();
    for version in [NEW, "1.2.0", "1.3.0"] {
        let release = scene.release(version);
        scene.installation().install(&release, &default()).unwrap();
    }
    scene.assert_runs("1.3.0");
    let versions = scene.versions();
    assert_eq!(versions.len(), 2, "{versions:?}");
    assert!(versions[0].starts_with("1.2.0-"), "{versions:?}");
}

#[test]
fn an_update_cannot_lose_a_command_without_notice() {
    let scene = Scene::with_old();
    let viewer = scene.release_with(NEW, &["cam-recorder-viewer"]);
    let error = scene.installation().install(&viewer, &default());
    let error = error.unwrap_err();
    assert!(matches!(&error, Error::MissingProgram(name) if name == "cam-recorder"));
    scene.assert_runs(OLD);
}

#[test]
fn commands_follow_the_version_that_a_rollback_activates() {
    let scene = Scene::new();
    let installation = scene.installation();
    let viewer = scene.release_with(OLD, &["cam-recorder-viewer"]);
    installation.install(&viewer, &default()).unwrap();
    assert_eq!(names(&scene.path("bin")), ["cam-recorder-viewer"]);
    installation
        .install(&scene.release(NEW), &default())
        .unwrap();
    scene.assert_runs(NEW);
    installation.roll_back().unwrap();
    assert_eq!(names(&scene.path("bin")), ["cam-recorder-viewer"]);
}

#[test]
fn a_version_records_its_camera_program() {
    let scene = Scene::new();
    let installation = scene.installation();
    let with = |version| Options {
        camera_program: Some(scene.camera_program(version, "5.11.5")),
        ..Options::default()
    };
    installation
        .install(&scene.release(OLD), &with(OLD))
        .unwrap();
    let release = scene.release(NEW);
    let error = installation.install(&release, &default()).unwrap_err();
    assert!(matches!(error, Error::CameraProgramNeeded), "{error}");
    scene.assert_runs(OLD);
    // It is no command.
    assert_eq!(
        names(&scene.path("bin")),
        ["cam-recorder", "cam-recorder-viewer"]
    );

    let change = installation.install(&release, &with(NEW)).unwrap();
    let directory = scene.root().join("versions").join(change.active.unwrap());
    let version = InstalledVersion::in_directory(&directory).unwrap().unwrap();
    assert_eq!(version.manifest().commit, commit(NEW));
    let (path, built) = version.camera_program().unwrap().unwrap();
    assert_eq!(built.sdk, "5.11.5");
    write_program(&path, "#!/bin/sh\n");
    let error = version.camera_program().unwrap_err();
    assert!(error.to_string().contains("not the one"), "{error}");

    let without = Options {
        without_camera_program: true,
        ..Options::default()
    };
    let change = installation.install(&release, &without).unwrap();
    let note = "not use cameras";
    assert!(change.notes.iter().any(|text| text.contains(note)));
}

#[test]
fn programs_that_were_not_installed_have_no_version() {
    assert!(InstalledVersion::of_this_program().unwrap().is_none());
}

#[test]
fn recordings_in_the_installation_survive() {
    let scene = Scene::with_old();
    let old = scene.root().join("versions").join(&scene.versions()[0]);
    let kept = [
        old.join("cam-recorder.h5"),
        old.join("run/recording.h5"),
        old.join("session.toml"),
        scene.root().join("notes.jsonl"),
        scene.path("bin/unrelated"),
    ];
    fs::create_dir(old.join("run")).unwrap();
    for path in &kept {
        fs::write(path, "precious").unwrap();
    }
    let installation = scene.installation();
    for version in [NEW, "1.2.0"] {
        let change = installation.install(&scene.release(version), &default());
        let notes = change.unwrap().notes;
        let is_told = notes.iter().any(|note| note.contains("other files"));
        assert_eq!(is_told, version != NEW, "{notes:?}");
    }
    let notes = installation.remove().unwrap().notes;
    assert!(notes[0].contains("other files"), "{notes:?}");
    for path in &kept {
        assert_eq!(fs::read_to_string(path).unwrap(), "precious");
    }
    assert!(!scene.path("bin/cam-recorder").exists());
    assert!(!old.join("cam-recorder").exists());
}

#[test]
fn nothing_is_removed_or_rolled_back_where_nothing_is_installed() {
    let scene = Scene::new();
    let installation = scene.installation();
    for result in [
        installation.roll_back(),
        installation.remove(),
        installation.use_native(),
    ] {
        assert!(matches!(result, Err(Error::NotInstalled)), "{result:?}");
    }
    assert!(names(scene.home.path()).is_empty());
}

const STAY: &str = "CAM_RECORDER_STAY";

/// Not a test of its own. Runs until it is killed if it was started by the next
/// test, as a recorder during an update.
#[test]
fn stay() {
    if env::var_os(STAY).is_some() {
        thread::sleep(Duration::from_secs(600));
    }
}

struct Recorder(Child);

impl Drop for Recorder {
    fn drop(&mut self) {
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}

#[test]
fn a_running_recorder_keeps_its_version() {
    let scene = Scene::with_old();
    let old = scene.versions().remove(0);
    let directory = scene.root().join("versions").join(&old);
    // A script would run as the shell, so this is a real program.
    let program = directory.join("cam-recorder-stay");
    fs::copy(env::current_exe().unwrap(), &program).unwrap();
    let recorder = loop {
        let started = Command::new(&program)
            .args(["--exact", "tests::changes::stay"])
            .env(STAY, "")
            .stdout(Stdio::null())
            .spawn();
        match started {
            Ok(child) => break Recorder(child),
            Err(error) if error.kind() == io::ErrorKind::ExecutableFileBusy => {}
            Err(error) => panic!("{error}"),
        }
    };
    let installation = scene.installation();
    let process = recorder.0.id();
    for version in [NEW, "1.2.0"] {
        let change = installation.install(&scene.release(version), &default());
        let notes = change.unwrap().notes;
        let note = format!("process {process} still runs {old}");
        assert!(notes.iter().any(|text| text.contains(&note)), "{notes:?}");
        assert!(directory.join("cam-recorder").exists());
    }
    scene.assert_runs("1.2.0");
    let error = installation.remove().unwrap_err();
    assert!(matches!(&error, Error::Running(found) if *found == [process]));
    scene.assert_runs("1.2.0");

    drop(recorder);
    installation
        .install(&scene.release("1.3.0"), &default())
        .unwrap();
    assert!(!directory.exists());
    installation.remove().unwrap();
    assert!(!scene.root().exists());
}
