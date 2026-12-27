//! Changes between versions that are installed.

use super::*;

fn default() -> Options {
    Options::default()
}

#[test]
fn an_update_leaves_one_version_and_can_also_go_back() {
    let scene = Scene::with_old();
    for version in [NEW, "1.2.0", OLD] {
        let release = scene.release(version);
        scene.installation().install(&release, &default()).unwrap();
        scene.assert_runs(version);
        let versions = scene.versions();
        assert_eq!(versions.len(), 1, "{versions:?}");
    }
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
    let damages: [fn(&Path); 4] = [
        |version| fs::remove_file(version.join("cam-recorder")).unwrap(),
        |version| write_program(&version.join("cam-recorder"), "#!/bin/sh\n"),
        |version| fs::write(version.join(MANIFEST), "{}").unwrap(),
        // Everything is there, but the shell says "Permission denied".
        |version| {
            let mode = fs::Permissions::from_mode(0o644);
            fs::set_permissions(version.join("cam-recorder"), mode).unwrap();
        },
    ];
    for damage in damages {
        let scene = Scene::with_old();
        damage(&scene.active());
        let installation = scene.installation();
        let status = installation.status().unwrap();
        assert!(status.active.unwrap().manifest.is_err());
        installation
            .install(&scene.release(OLD), &default())
            .unwrap();
        scene.assert_runs(OLD);
        let status = installation.status().unwrap();
        assert!(status.active.unwrap().manifest.is_ok());
    }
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
fn an_update_can_bring_new_commands() {
    let scene = Scene::new();
    let installation = scene.installation();
    let viewer = scene.release_with(OLD, &["cam-recorder-viewer"]);
    installation.install(&viewer, &default()).unwrap();
    assert_eq!(names(&scene.path("bin")), ["cam-recorder-viewer"]);
    installation
        .install(&scene.release(NEW), &default())
        .unwrap();
    scene.assert_runs(NEW);
}

#[test]
fn a_version_records_its_camera_program() {
    let scene = Scene::new();
    let installation = scene.installation();
    let with = |version| Options {
        cameras: Cameras::Ready(scene.camera_program(version, "5.11.5")),
        ..Options::default()
    };
    installation
        .install(&scene.release(OLD), &with(OLD))
        .unwrap();
    let release = scene.release(NEW);
    let error = installation.install(&release, &default()).unwrap_err();
    // It remembers the cameras and would build the program itself.
    assert!(matches!(error, Error::CameraBuild(_)), "{error}");
    scene.assert_runs(OLD);
    // It is no command.
    assert_eq!(
        names(&scene.path("bin")),
        ["cam-recorder", "cam-recorder-viewer"]
    );

    installation.install(&release, &with(NEW)).unwrap();
    let version = InstalledVersion::in_directory(&scene.active());
    let version = version.unwrap().unwrap();
    assert_eq!(version.manifest().commit, commit(NEW));
    let (path, built) = version.camera_program().unwrap().unwrap();
    assert_eq!(built.sdk, "5.11.5");
    write_program(&path, "#!/bin/sh\n");
    let error = version.camera_program().unwrap_err();
    assert!(error.to_string().contains("not the one"), "{error}");

    let without = Options {
        cameras: Cameras::No,
        ..Options::default()
    };
    let change = installation.install(&release, &without).unwrap();
    let note = "not use cameras";
    assert!(change.notes.iter().any(|text| text.contains(note)));
}

#[test]
fn programs_that_were_not_installed_have_no_version() {
    assert!(InstalledVersion::of_this_program().unwrap().is_none());
    let scene = Scene::with_old();
    let release = scene.release(NEW);
    let unpacked = [
        release.clone(),
        // Even with a name like that of an installed version.
        release.with_file_name(&scene.versions()[0]),
    ];
    fs::rename(&unpacked[0], &unpacked[1]).unwrap();
    scene.release(NEW);
    for directory in unpacked {
        assert!(directory.join(MANIFEST).exists());
        let version = InstalledVersion::in_directory(&directory).unwrap();
        assert!(version.is_none(), "{}", directory.display());
    }
}

#[test]
fn nothing_is_uninstalled_where_nothing_is_installed() {
    let scene = Scene::new();
    let result = scene.installation().uninstall();
    assert!(matches!(result, Err(Error::NotInstalled)), "{result:?}");
    assert!(names(scene.home.path()).is_empty());
}
