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
    assert!(matches!(result, Err(Error::NotInstalled(_))), "{result:?}");
    let place = scene.root().display().to_string();
    let error = result.unwrap_err().to_string();
    assert!(
        error.contains(&place) && error.contains("XDG_DATA_HOME"),
        "{error}"
    );
    assert!(names(scene.home.path()).is_empty());
}

/// The manifest still says what there was if another file is damaged.
#[test]
fn a_damaged_version_does_not_hide_what_an_update_would_lose() {
    let scene = Scene::new();
    let installation = scene.installation();
    let options = Options {
        cameras: Cameras::Ready(scene.camera_program(OLD, "5.11")),
        ..Options::default()
    };
    installation.install(&scene.release(OLD), &options).unwrap();
    let damaged = scene.active();
    write_program(&damaged.join("cam-recorder-viewer"), "#!/bin/sh\n");
    let error = installation.install(&scene.release(NEW), &default());
    let error = error.unwrap_err();
    // The camera program would have to be built, but not on this computer.
    assert!(error.to_string().contains("SDK"), "{error}");
    let viewer = scene.release_with(NEW, &["cam-recorder-viewer"]);
    let error = installation.install(&viewer, &default()).unwrap_err();
    assert!(matches!(error, Error::MissingProgram(_)), "{error}");
    assert_eq!(scene.active(), damaged);

    fs::write(damaged.join(MANIFEST), "{}").unwrap();
    let without = Options {
        cameras: Cameras::No,
        ..default()
    };
    let source = Source::File(scene.release(NEW));
    let plan = installation.plan_install(&source, &without).unwrap();
    assert!(plan[0].contains("could not be checked"), "{plan:?}");
    let change = installation.install(&scene.release(NEW), &without).unwrap();
    let is_told = |note: &String| note.contains("could not be checked");
    assert!(change.notes.iter().any(is_told), "{change:?}");
    scene.assert_runs(NEW);
    // Nothing proves whose files these are, so a person has to decide.
    let status = installation.status().unwrap();
    assert_eq!(status.others[0].directory, damaged);
    assert!(!status.others[0].is_removable);
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn a_version_that_cannot_be_removed_stops_nothing_else() {
    let scene = Scene::with_old();
    let installation = scene.installation();
    let kept = scene.active();
    set_mode(&kept, 0o555);
    for version in [NEW, "1.2.0"] {
        let change = installation
            .install(&scene.release(version), &default())
            .unwrap();
        let is_told = |note: &String| note.contains("was not removed: cannot");
        assert!(change.notes.iter().any(is_told), "{change:?}");
        let command = format!("`chmod u+w '{}'`", kept.display());
        let is_told = |note: &String| note.contains(&command);
        assert!(change.notes.iter().any(is_told), "{change:?}");
        let next = installation.status().unwrap().others[0].next_step();
        assert!(next.contains(&command), "{next}");
        scene.assert_runs(version);
        assert_eq!(scene.versions().len(), 2);
    }
    let error = installation.uninstall().unwrap_err();
    assert!(matches!(error, Error::Incomplete { .. }));
    let name = kept.file_name().unwrap().to_str().unwrap();
    assert!(error.to_string().contains(name), "{error}");
    assert_eq!(scene.versions(), [name]);
    assert!(names(&scene.path("bin")).is_empty());

    set_mode(&kept, 0o755);
    installation.uninstall().unwrap();
    assert!(!scene.root().exists());
}

#[test]
fn a_manifest_without_the_right_to_write_is_no_obstacle() {
    let scene = Scene::with_old();
    set_mode(&scene.active().join(MANIFEST), 0o444);
    let change = scene
        .installation()
        .install(&scene.release(NEW), &default())
        .unwrap();
    assert!(!change.notes.iter().any(|note| note.contains("not removed")));
    assert_eq!(scene.versions().len(), 1);
}

/// Some directories above a home cannot be synced, for example where it is only
/// mounted when it is used.
#[test]
fn a_directory_that_cannot_be_synced_is_no_obstacle_if_it_existed() {
    for kind in [io::ErrorKind::InvalidInput, io::ErrorKind::Unsupported] {
        let scene = Scene::new();
        let home = scene.home.path().to_owned();
        let above = home.parent().unwrap().to_owned();
        let gate: Gate = Arc::new(move |step, path: &Path| {
            if step == Step::SyncDirectory && path == above {
                return Err(kind.into());
            }
            Ok(())
        });
        Scene::with_gate(&home, gate)
            .install(&scene.release(NEW), &default())
            .unwrap();
        scene.assert_runs(NEW);
    }
}

#[test]
fn damaged_settings_leave_a_way_out() {
    let scene = Scene::new();
    let installation = scene.installation();
    let options = Options {
        commands: Some(scene.path("own")),
        ..Options::default()
    };
    let release = scene.release(OLD);
    installation.install(&release, &options).unwrap();
    let settings = scene.root().join("settings.json");
    fs::write(&settings, "{").unwrap();
    let status = installation.status().unwrap();
    assert!(status.active.unwrap().manifest.is_ok());
    let problem = status.problem.unwrap().to_string();
    assert!(problem.contains("Move it away"), "{problem}");
    let error = installation.uninstall().unwrap_err().to_string();
    assert!(error.contains("--command-directory"), "{error}");

    // As the message says.
    fs::remove_file(&settings).unwrap();
    let before = names(&scene.path("own"));
    // Without the file, nobody knows this directory.
    for result in [
        installation.uninstall(),
        installation.install(&scene.release(NEW), &default()),
    ] {
        let error = result.unwrap_err();
        assert!(matches!(error, Error::UnknownCommandDirectory(_)));
        assert!(error.to_string().contains("--command-directory"), "{error}");
        assert_eq!(names(&scene.path("own")), before);
        assert!(!scene.path("bin").exists());
    }
    installation.install(&release, &options).unwrap();
    installation.uninstall().unwrap();
    assert!(names(&scene.path("own")).is_empty());
}

#[test]
fn the_commands_of_a_damaged_version_are_shown() {
    let scene = Scene::with_old();
    fs::remove_file(scene.active().join("cam-recorder-viewer")).unwrap();
    fs::remove_file(scene.path("bin/cam-recorder")).unwrap();
    let status = scene.installation().status().unwrap();
    assert!(status.active.unwrap().manifest.is_err());
    let owners: Vec<_> = status
        .commands
        .into_iter()
        .map(|(_, owner)| owner)
        .collect();
    assert_eq!(owners, [Owner::Nobody, Owner::ThisInstallation]);
}

#[test]
fn a_linked_data_directory_stays() {
    let scene = Scene::new();
    let real = scene.path("large-disk");
    fs::create_dir_all(&real).unwrap();
    fs::create_dir(scene.path("data")).unwrap();
    symlink(&real, scene.root()).unwrap();
    let installation = scene.installation();
    installation
        .install(&scene.release(NEW), &default())
        .unwrap();
    scene.assert_runs(NEW);
    let change = installation.uninstall().unwrap();
    assert_eq!(change.notes, [""; 0]);
    assert!(scene.root().is_symlink());
    assert!(names(&real).is_empty());
}

#[test]
fn a_leftover_of_somebody_else_does_not_block_its_release() {
    let model = Scene::new();
    let install = |scene: &Scene| {
        let release = scene.release(NEW);
        scene.installation().install(&release, &default()).unwrap()
    };
    install(&model);
    let name = &model.versions()[0];

    let scene = Scene::with_old();
    let leftovers = [format!("{name}.new"), format!("{name}.new.2")];
    for leftover in &leftovers {
        let directory = scene.root().join("versions").join(leftover);
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("cam-recorder"), "mine").unwrap();
    }
    let change = install(&scene);
    scene.assert_runs(NEW);
    assert_eq!(scene.active().file_name().unwrap(), &**name);
    for leftover in &leftovers {
        let is_told = |note: &String| note.contains(leftover) && note.contains("Delete it");
        assert!(change.notes.iter().any(is_told), "{change:?}");
        let file = scene.root().join("versions").join(leftover);
        let file = file.join("cam-recorder");
        assert_eq!(fs::read_to_string(file).unwrap(), "mine");
    }
}

#[test]
fn a_link_in_the_place_of_a_version_is_not_used() {
    let scene = Scene::with_old();
    let name = scene.versions().remove(0);
    let versions = scene.root().join("versions");
    let real = format!("{name}.2");
    fs::rename(versions.join(&name), versions.join(&real)).unwrap();
    symlink(&real, versions.join(&name)).unwrap();
    let current = scene.root().join("current");
    fs::remove_file(&current).unwrap();
    symlink(Path::new("versions").join(&real), &current).unwrap();
    let installation = scene.installation();
    let change = installation.install(&scene.release(OLD), &default());
    let notes = change.unwrap().notes;
    scene.assert_runs(OLD);
    let active = installation.status().unwrap().active.unwrap();
    assert!(active.manifest.is_ok());
    assert_eq!(active.name, real);
    let link = versions.join(&name).display().to_string();
    assert!(notes.iter().any(|note| note.contains(&link)), "{notes:?}");

    // Also if the active version is the link.
    fs::remove_file(&current).unwrap();
    symlink(Path::new("versions").join(&name), &current).unwrap();
    assert!(
        installation
            .status()
            .unwrap()
            .active
            .unwrap()
            .manifest
            .is_err()
    );
    installation
        .install(&scene.release(OLD), &default())
        .unwrap();
    scene.assert_runs(OLD);
    assert_eq!(installation.status().unwrap().active.unwrap().name, real);
}

/// The versions still show that there must be commands somewhere.
#[test]
fn lost_settings_are_also_noticed_without_an_active_version() {
    let scene = Scene::with_old();
    fs::remove_file(scene.root().join("settings.json")).unwrap();
    fs::remove_file(scene.root().join("current")).unwrap();
    let installation = scene.installation();
    let error = installation.uninstall().unwrap_err();
    assert!(matches!(error, Error::UnknownCommandDirectory(_)));
    assert_eq!(names(&scene.path("bin")).len(), 2);
    // As the message says.
    let options = Options {
        commands: Some(scene.path("bin")),
        ..Options::default()
    };
    installation.install(&scene.release(OLD), &options).unwrap();
    assert_eq!(installation.uninstall().unwrap().notes, [""; 0]);
    assert!(names(&scene.path("bin")).is_empty());
    assert!(!scene.root().exists());
}
