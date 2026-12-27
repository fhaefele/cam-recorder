//! Commands and files that belong to somebody else.

use std::env;

use super::*;

#[test]
fn other_programs_are_named_and_never_replaced() {
    type Create = fn(&Scene, &Path);
    let cases: [(&str, Create); 5] = [
        ("it is a file", |_, path| write_program(path, "#!/bin/sh\n")),
        ("it is a directory", |_, path| {
            fs::create_dir(path).unwrap();
        }),
        ("which is missing", |scene, path| {
            symlink(scene.path("nowhere"), path).unwrap();
        }),
        ("the tool that uv installed in", |scene, path| {
            let tool = scene.path("uv/tools/cam-recorder");
            fs::create_dir_all(tool.join("bin")).unwrap();
            fs::write(tool.join("uv-receipt.toml"), "").unwrap();
            write_program(&tool.join("bin/cam-recorder-viewer"), "#!/bin/sh\n");
            symlink(tool.join("bin/cam-recorder-viewer"), path).unwrap();
        }),
        (
            "another installation of cam-recorder in /elsewhere/cam-recorder-install",
            |_, path| {
                let root = Path::new("/elsewhere/cam-recorder-install");
                symlink(root.join("current/cam-recorder-viewer"), path).unwrap();
            },
        ),
    ];
    for (owner, create) in cases {
        let scene = Scene::new();
        fs::create_dir(scene.path("bin")).unwrap();
        let path = scene.path("bin/cam-recorder-viewer");
        create(&scene, &path);
        let before = path.symlink_metadata().unwrap();
        let release = scene.release(NEW);
        let installation = scene.installation();
        let error = installation
            .install(&release, &Options::default())
            .expect_err(owner);
        assert!(error.to_string().contains(owner), "{error}");
        assert!(error.to_string().contains("--command-directory"), "{error}");
        assert_eq!(names(&scene.path("bin")), ["cam-recorder-viewer"]);
        let after = path.symlink_metadata().unwrap();
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
        assert!(!scene.root().exists());

        // Both exist side by side in different directories.
        let options = Options {
            commands: Some(scene.path("own")),
            ..Options::default()
        };
        installation.install(&release, &options).unwrap();
        let expected = ["cam-recorder", "cam-recorder-viewer"];
        assert_eq!(names(&scene.path("own")), expected);
        // An update finds the directory, and so does the end.
        let release = scene.release("1.2.0");
        installation.install(&release, &Options::default()).unwrap();
        assert_eq!(names(&scene.path("own")), expected);
        installation.uninstall().unwrap();
        assert!(names(&scene.path("own")).is_empty());
        assert_eq!(names(&scene.path("bin")), ["cam-recorder-viewer"]);
    }
}

#[test]
fn an_update_does_not_move_the_commands() {
    let scene = Scene::with_old();
    let options = Options {
        commands: Some(scene.path("elsewhere")),
        ..Options::default()
    };
    let result = scene.installation().install(&scene.release(NEW), &options);
    assert!(
        matches!(&result, Err(Error::OtherCommandDirectory(found)) if *found == scene.path("bin"))
    );
    scene.assert_runs(OLD);
    assert!(!scene.path("elsewhere").exists());

    // The same one with another name is no other one.
    symlink(scene.path("bin"), scene.path("link")).unwrap();
    for name in ["link", "data/../bin"] {
        let options = Options {
            commands: Some(scene.path(name)),
            ..Options::default()
        };
        let release = scene.release(NEW);
        scene.installation().install(&release, &options).unwrap();
        scene.assert_runs(NEW);
    }
}

/// Programs are started between the first look at the names and their use.
#[test]
fn a_name_that_is_taken_during_the_installation_is_not_overlooked() {
    let scene = Scene::new();
    let foreign = scene.path("bin/cam-recorder-viewer");
    let versions = scene.root().join("versions");
    let gate = gate_when(
        move |step, path| step == Step::Rename && path.starts_with(&versions),
        {
            let foreign = foreign.clone();
            move || {
                fs::create_dir_all(foreign.parent().unwrap())?;
                fs::write(&foreign, "mine")
            }
        },
    );
    let result =
        Scene::with_gate(scene.home.path(), gate).install(&scene.release(NEW), &Options::default());
    assert!(matches!(&result, Err(Error::ForeignCommand { path, .. }) if *path == foreign));
    assert_eq!(names(&scene.path("bin")), ["cam-recorder-viewer"]);
    assert_eq!(fs::read_to_string(foreign).unwrap(), "mine");
    assert!(!scene.root().exists());
}

#[test]
fn an_installation_is_recognised_through_another_path_of_the_home() {
    let scene = Scene::new();
    let other_name = tempfile::tempdir().unwrap();
    let link = other_name.path().join("home");
    symlink(scene.home.path(), &link).unwrap();
    let through_link = Scene::at(&link);
    through_link
        .install(&scene.release(OLD), &Options::default())
        .unwrap();
    let installation = scene.installation();
    installation
        .install(&scene.release(NEW), &Options::default())
        .unwrap();
    scene.assert_runs(NEW);
    let change = installation.uninstall().unwrap();
    assert_eq!(change.notes, [""; 0]);
    assert!(names(&scene.path("bin")).is_empty());
    assert!(!scene.root().exists());
}

/// Files that look like those of a release, but are not.
fn write_foreign(directory: &Path) -> Vec<PathBuf> {
    let files = [
        "analysis/manifest.json",
        "session-7/LICENSE",
        "session-7/cam-recorder",
        "1.0.0-aaaaaaaaaaaa-bbbbbbbbbbbb/manifest.json",
        "1.0.0-aaaaaaaaaaaa-bbbbbbbbbbbb.new/manifest.json",
        "1.0.0-aaaaaaaaaaaa-bbbbbbbbbbbb.new/recording.h5",
        "manifest.json",
    ];
    fs::create_dir_all(directory.join("empty-output")).unwrap();
    let files = files.map(|file| directory.join(file));
    for file in &files {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "precious").unwrap();
    }
    [files.to_vec(), vec![directory.join("empty-output")]].concat()
}

fn assert_precious(paths: &[PathBuf]) {
    for path in paths {
        let is_there = path.is_dir() || fs::read(path).is_ok_and(|text| text == b"precious");
        assert!(is_there, "{}", path.display());
    }
}

#[test]
fn files_of_others_survive_among_the_versions() {
    let scene = Scene::with_old();
    let foreign = write_foreign(&scene.root().join("versions"));
    let installation = scene.installation();
    installation
        .install(&scene.release(NEW), &Options::default())
        .unwrap();
    scene.assert_runs(NEW);
    assert_precious(&foreign);
    let notes = installation.uninstall().unwrap().notes;
    assert!(!notes.is_empty());
    assert_precious(&foreign);
}

#[test]
fn a_link_in_the_place_of_the_versions_is_refused() {
    let scene = Scene::with_old();
    let foreign = write_foreign(&scene.path("thesis"));
    let versions = scene.root().join("versions");
    fs::rename(&versions, scene.path("moved")).unwrap();
    symlink(scene.path("thesis"), &versions).unwrap();
    let installation = scene.installation();
    for result in [
        installation.install(&scene.release(NEW), &Options::default()),
        installation.uninstall(),
    ] {
        assert!(matches!(&result, Err(Error::Unexpected(path)) if *path == versions));
        assert_precious(&foreign);
    }
}

#[test]
fn recordings_in_a_version_survive() {
    let scene = Scene::with_old();
    let old = scene.active();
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
    let change = installation.install(&scene.release(NEW), &Options::default());
    let notes = change.unwrap().notes;
    let is_told = |notes: &[String]| notes.iter().any(|note| note.contains("somebody else"));
    assert!(is_told(&notes), "{notes:?}");
    assert!(!old.join("cam-recorder").exists());
    let notes = installation.uninstall().unwrap().notes;
    assert!(is_told(&notes), "{notes:?}");
    assert_precious(&kept);
    assert!(!scene.path("bin/cam-recorder").exists());

    installation
        .install(&scene.release(NEW), &Options::default())
        .unwrap();
    scene.assert_runs(NEW);
    assert_precious(&kept);
}

/// Moves something of somebody else to a path, as `mv` does.
fn put(scene: &Scene, path: &Path) {
    let new = scene.path("new");
    fs::write(&new, "precious").unwrap();
    fs::rename(new, path).unwrap();
}

#[test]
fn a_replaced_link_to_the_version_stops_every_change() {
    let scene = Scene::with_old();
    let current = scene.root().join("current");
    let commands = ["cam-recorder", "cam-recorder-viewer"];
    let targets = || commands.map(|name| fs::read_link(scene.path("bin").join(name)).unwrap());
    let before = (targets(), scene.versions());
    let elsewhere = scene.path("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    // No version has a name with more than one part.
    let nested = PathBuf::from("versions/1/subdir-aaaaaaaaaaaa-bbbbbbbbbbbb");
    fs::remove_file(&current).unwrap();
    for target in [None, Some(elsewhere), Some(nested)] {
        if let Some(target) = &target {
            symlink(target, &current).unwrap();
        } else {
            put(&scene, &current);
        }
        let installation = scene.installation();
        for result in [
            installation.uninstall(),
            installation.install(&scene.release(NEW), &Options::default()),
        ] {
            let error = result.unwrap_err();
            assert!(matches!(&error, Error::Unexpected(path) if *path == current));
            assert!(error.to_string().contains("Move it away"), "{error}");
            assert_eq!((targets(), scene.versions()), before);
            if let Some(target) = &target {
                assert_eq!(fs::read_link(&current).unwrap(), *target);
            } else {
                assert_precious(std::slice::from_ref(&current));
            }
        }
        // As the message says.
        fs::remove_file(&current).unwrap();
    }
    assert_eq!(scene.installation().uninstall().unwrap().notes, [""; 0]);
    assert!(names(&scene.path("bin")).is_empty());
    assert!(!scene.root().exists());
}

#[test]
fn a_command_that_is_replaced_before_a_failure_stays() {
    let scene = Scene::new();
    let command = scene.path("bin/cam-recorder");
    let gate = gate_when(
        |step, path| step == Step::Rename && path.ends_with("current"),
        {
            let command = command.clone();
            move || {
                fs::remove_file(&command)?;
                fs::write(&command, "precious")?;
                Err(io::ErrorKind::StorageFull.into())
            }
        },
    );
    let error = Scene::with_gate(scene.home.path(), gate)
        .install(&scene.release(NEW), &Options::default())
        .unwrap_err();
    let named = format!("has replaced {}", command.display());
    assert!(error.to_string().contains(&named), "{error}");
    assert_precious(&[command]);
    assert_eq!(names(&scene.path("bin")), ["cam-recorder"]);
    assert!(!scene.root().exists());
}

#[test]
fn links_of_the_user_into_the_installation_stay() {
    let scene = Scene::with_old();
    let current = scene.root().join("current");
    let links = [
        ("manifest.json", "manifest.json"),
        ("LICENSE", "LICENSE"),
        (CAMERA_PROGRAM, CAMERA_PROGRAM),
        ("record", "cam-recorder"),
    ]
    .map(|(name, target)| (scene.path("bin").join(name), current.join(target)));
    for (link, target) in &links {
        symlink(target, link).unwrap();
    }
    let installation = scene.installation();
    installation
        .install(&scene.release(NEW), &Options::default())
        .unwrap();
    installation.uninstall().unwrap();
    for (link, _) in &links {
        assert!(link.is_symlink(), "{}", link.display());
    }
    assert_eq!(names(&scene.path("bin")).len(), links.len());
}

#[test]
fn a_file_that_replaced_one_of_a_version_stays() {
    let scene = Scene::with_old();
    let replaced = scene.active().join("cam-recorder");
    put(&scene, &replaced);
    let change = scene
        .installation()
        .install(&scene.release(NEW), &Options::default());
    let notes = change.unwrap().notes;
    let named = format!(
        "{} is still there, because it contains cam-recorder from somebody else",
        replaced.parent().unwrap().display()
    );
    assert!(notes.iter().any(|note| note.contains(&named)), "{notes:?}");
    assert_eq!(names(replaced.parent().unwrap()), ["cam-recorder"]);
    assert_precious(&[replaced]);
    scene.assert_runs(NEW);
}

#[test]
fn foreign_files_with_the_names_of_the_installer_stop_every_change() {
    for name in [
        "current.new",
        "settings.json.cam-recorder-new",
        "settings.json",
        "lock",
        "versions",
        "current",
    ] {
        // The directory of the installation can have existed before.
        let scene = Scene::new();
        fs::create_dir_all(scene.root()).unwrap();
        let foreign = scene.root().join(name);
        put(&scene, &foreign);
        let installation = scene.installation();
        for release in [scene.path("missing"), scene.release(NEW)] {
            let error = installation
                .install(&release, &Options::default())
                .unwrap_err();
            if release.exists() {
                assert!(error.to_string().contains(name), "{error}");
            }
            assert_eq!(names(&scene.root()), [name]);
            assert_precious(std::slice::from_ref(&foreign));
            assert!(!scene.path("bin").exists());
        }

        let scene = Scene::with_old();
        let foreign = scene.root().join(name);
        if foreign.is_dir() && !foreign.is_symlink() {
            fs::rename(&foreign, scene.path("moved")).unwrap();
        }
        put(&scene, &foreign);
        let before = (names(&scene.root()), names(&scene.path("bin")));
        let error = scene.installation().uninstall().unwrap_err();
        assert!(error.to_string().contains(name), "{error}");
        assert_eq!((names(&scene.root()), names(&scene.path("bin"))), before);
        assert_precious(&[foreign]);
    }
}

/// Only a file that is not in place yet can be incomplete.
#[test]
fn settings_of_somebody_else_stay_whatever_their_permissions_are() {
    let scene = Scene::new();
    fs::create_dir_all(scene.root()).unwrap();
    let foreign = scene.root().join("settings.json");
    put(&scene, &foreign);
    fs::set_permissions(&foreign, fs::Permissions::from_mode(0o200)).unwrap();
    scene
        .installation()
        .install(&scene.release(NEW), &Options::default())
        .unwrap_err();
    fs::set_permissions(&foreign, fs::Permissions::from_mode(0o600)).unwrap();
    assert_precious(&[foreign]);
}

/// Linux follows it from the directory of the link, and not from that in which the
/// installer was started.
#[test]
fn a_relative_link_belongs_to_somebody_else() {
    const HOME: &str = "CAM_RECORDER_RELATIVE_HOME";
    if let Some(home) = env::var_os(HOME) {
        Scene::at(Path::new(&home)).uninstall().unwrap();
        return;
    }
    let scene = Scene::with_old();
    let link = scene.path("bin/cam-recorder");
    let target = Path::new("cam-recorder-install/current/cam-recorder");
    fs::remove_file(&link).unwrap();
    symlink(target, &link).unwrap();
    let program = scene.path("bin").join(target);
    fs::create_dir_all(program.parent().unwrap()).unwrap();
    write_program(&program, version_script("cam-recorder", "9.9.9"));
    let output = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "tests::owners::a_relative_link_belongs_to_somebody_else",
        ])
        .env(HOME, scene.home.path())
        .current_dir(scene.path("data"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!scene.root().exists());
    assert_eq!(scene.runs("cam-recorder"), "cam-recorder 9.9.9");
}

/// The remedy of a first installation is refused later.
#[test]
fn the_remedy_for_a_foreign_command_works_for_an_update() {
    let scene = Scene::new();
    let installation = scene.installation();
    let viewer = scene.release_with(OLD, &["cam-recorder-viewer"]);
    installation.install(&viewer, &Options::default()).unwrap();
    let foreign = scene.path("bin/cam-recorder");
    put(&scene, &foreign);
    let release = scene.release(NEW);
    let error = installation
        .install(&release, &Options::default())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("Otherwise uninstall, and install again"),
        "{error}"
    );
    // As the message says.
    installation.uninstall().unwrap();
    let options = Options {
        commands: Some(scene.path("own")),
        ..Options::default()
    };
    installation.install(&release, &options).unwrap();
    assert_eq!(names(&scene.path("own")).len(), 2);
    assert_precious(&[foreign]);
}

/// Something can take the place of a file after the installer has looked at the
/// installation, so it looks again right before each change.
#[test]
fn what_is_replaced_at_the_last_moment_stays() {
    type Place = fn(&Scene) -> PathBuf;
    let cases: [(&str, Step, Place); 8] = [
        ("update", Step::Rename, |scene| scene.root().join("current")),
        ("update", Step::Remove, |scene| {
            scene.active().join("cam-recorder")
        }),
        ("update", Step::Remove, |scene| {
            scene.active().join(MANIFEST)
        }),
        ("uninstall", Step::Remove, |scene| {
            scene.path("bin/cam-recorder")
        }),
        ("uninstall", Step::Remove, |scene| {
            scene.root().join("current")
        }),
        ("uninstall", Step::Remove, |scene| {
            scene.active().join(MANIFEST)
        }),
        ("uninstall", Step::Remove, |scene| {
            scene.root().join("settings.json")
        }),
        ("uninstall", Step::Remove, |scene| scene.root().join("lock")),
    ];
    for (change, step, place) in cases {
        let scene = Scene::with_old();
        let path = place(&scene);
        let shown = format!("{change}: {}", path.display());
        let gate = gate_when(
            {
                let path = path.clone();
                move |found, at| found == step && at == path
            },
            {
                let path = path.clone();
                move || {
                    fs::remove_file(&path)?;
                    fs::write(&path, "precious")
                }
            },
        );
        let installation = Scene::with_gate(scene.home.path(), gate);
        let result = if change == "update" {
            installation.install(&scene.release(NEW), &Options::default())
        } else {
            installation.uninstall()
        };
        let found = fs::read_to_string(&path).ok();
        assert_eq!(found.as_deref(), Some("precious"), "{shown}: {result:?}");
    }
}

/// Nothing is cleaned up before the link leads to the new version.
#[test]
fn another_link_to_the_active_version_costs_no_version() {
    let missing = "versions/9.9.9-aaaaaaaaaaaa-bbbbbbbbbbbb";
    for is_before in [true, false] {
        let scene = Scene::with_old();
        let old = scene.active();
        let current = scene.root().join("current");
        let is_switched = Mutex::new(false);
        let gate: Gate = Arc::new({
            let (current, new) = (current.clone(), scene.root().join("current.new"));
            move |step, path: &Path| {
                let mut is_switched = is_switched.lock().unwrap();
                let is_switch = step == Step::Rename && path == current;
                let is_after = *is_switched && step == Step::SyncDirectory;
                *is_switched = is_switch;
                let link = match is_before {
                    true if is_switch => &new,
                    false if is_after => &current,
                    _ => return Ok(()),
                };
                fs::remove_file(link)?;
                symlink(missing, link)
            }
        });
        let result = Scene::with_gate(scene.home.path(), gate)
            .install(&scene.release(NEW), &Options::default());
        let error = result.unwrap_err();
        assert!(old.join("cam-recorder").exists(), "{error}");
        if is_before {
            assert!(matches!(error, Error::Unexpected(_)), "{error}");
            scene.assert_runs(OLD);
            assert_eq!(scene.versions().len(), 1);
        } else {
            assert!(matches!(error, Error::Incomplete { .. }), "{error}");
            assert_eq!(scene.versions().len(), 2);
        }
        let installation = scene.installation();
        installation
            .install(&scene.release(NEW), &Options::default())
            .unwrap();
        scene.assert_runs(NEW);
    }
}

/// The name that the file has until it is complete can get another content.
#[test]
fn settings_that_somebody_exchanges_before_they_are_in_place_are_not_used() {
    let scene = Scene::new();
    let path = scene.root().join("settings.json");
    let new = Disk::unfinished(&path);
    let is_it = {
        let path = path.clone();
        move |step, found: &Path| step == Step::Rename && found == path
    };
    let gate = gate_when(is_it, {
        let new = new.clone();
        move || fs::write(&new, "precious")
    });
    let error = Scene::with_gate(scene.home.path(), gate)
        .install(&scene.release(NEW), &Options::default())
        .unwrap_err();
    assert!(
        matches!(&error, Error::Unexpected(found) if *found == new),
        "{error}"
    );
    assert!(!path.exists());
    assert_eq!(fs::read(&new).unwrap(), b"precious");
}

#[test]
fn an_incomplete_build_marker_proves_nothing_about_other_files() {
    let scene = Scene::with_old();
    let work = scene.root().join("built");
    fs::create_dir(&work).unwrap();
    let mark = work.join("CACHEDIR.TAG");
    fs::write(&mark, "").unwrap();
    fs::set_permissions(&mark, fs::Permissions::from_mode(ownership::INCOMPLETE)).unwrap();
    let foreign = work.join("mine");
    fs::write(&foreign, "precious").unwrap();
    let installation = scene.installation();
    assert!(matches!(installation.repair(), Err(Error::Unexpected(path)) if path == work));
    assert_precious(std::slice::from_ref(&foreign));
    fs::remove_file(foreign).unwrap();
    installation.repair().unwrap();
    assert!(!work.exists());
}
