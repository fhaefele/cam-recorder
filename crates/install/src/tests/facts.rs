//! What an installation knows about itself, and what happens if it is missing or
//! wrong. Each row of the table in the documentation of the crate has tests here,
//! under a comment that names it.

use super::*;

fn default() -> Options {
    Options::default()
}

fn commands_in(directory: PathBuf) -> Options {
    Options {
        commands: Some(directory),
        ..default()
    }
}

fn told(change: Result<Change, Error>, text: &str) {
    let notes = change.unwrap().notes;
    assert!(notes.iter().any(|note| note.contains(text)), "{notes:?}");
}

/// Everything that an installation consists of, with the content of the files.
fn state(scene: &Scene) -> Vec<(PathBuf, String)> {
    let mut found = Vec::new();
    let mut open = vec![scene.root(), scene.path("bin"), scene.path("own")];
    while let Some(path) = open.pop() {
        if let Ok(target) = fs::read_link(&path) {
            found.push((path, target.display().to_string()));
        } else if path.is_dir() {
            open.extend(names(&path).iter().map(|name| path.join(name)));
            found.push((path, String::new()));
        } else if let Ok(content) = fs::read(&path) {
            found.push((path, sha256(&content)));
        }
    }
    found.sort();
    found
}

/// A release whose recorder does not start.
fn broken(scene: &Scene) -> PathBuf {
    let release = scene.release("1.9.0");
    write_program(&release.join("cam-recorder"), "#!/bin/sh\nexit 1\n");
    write_manifest(&release, "1.9.0", &["cam-recorder", "cam-recorder-viewer"]);
    release
}

// Which files a version has: its manifest.

#[test]
fn a_manifest_that_is_missing_or_wrong() {
    for content in [None, Some("{}")] {
        let scene = Scene::with_old();
        let damaged = scene.active();
        match content {
            None => fs::remove_file(damaged.join(MANIFEST)).unwrap(),
            Some(content) => fs::write(damaged.join(MANIFEST), content).unwrap(),
        }
        let installation = scene.installation();
        let status = installation.status().unwrap();
        assert!(status.active.unwrap().manifest.is_err());
        let change = installation.install(&scene.release(NEW), &default());
        let notes = change.unwrap().notes;
        for text in ["could not be checked", &*damaged.to_string_lossy()] {
            assert!(notes.iter().any(|note| note.contains(text)), "{notes:?}");
        }
        scene.assert_runs(NEW);
        // Nothing proves whose files these are.
        assert!(damaged.join("cam-recorder").exists());
    }
}

// Which version is active: the link `current`.

#[test]
fn a_missing_link_to_the_active_version() {
    let scene = Scene::new();
    let installation = scene.installation();
    let with_cameras = Options {
        cameras: Cameras::Ready(scene.camera_program(OLD, "5.11.10")),
        ..default()
    };
    installation
        .install(&scene.release(OLD), &with_cameras)
        .unwrap();
    let command = scene.path("bin/cam-recorder");
    let link = fs::read_link(&command).unwrap();
    let refused = |release: &Path, options: &Options, problem: &str| {
        let before = state(&scene);
        let error = installation.install(release, options).unwrap_err();
        assert!(error.to_string().contains(problem), "{error}");
        assert_eq!(state(&scene), before, "{problem}");
    };
    fs::remove_file(scene.root().join("current")).unwrap();
    let release = scene.release(NEW);
    refused(&release, &default(), "camera program");
    let viewer = scene.release_with("1.2.0", &["cam-recorder-viewer"]);
    refused(&viewer, &default(), "has no cam-recorder,");
    let without_cameras = Options {
        cameras: Cameras::No,
        ..default()
    };
    refused(&broken(&scene), &without_cameras, "cannot be used");
    fs::remove_file(&command).unwrap();
    fs::write(&command, "mine").unwrap();
    refused(&release, &without_cameras, "belongs to another program");
    fs::remove_file(&command).unwrap();
    symlink(link, &command).unwrap();

    installation.install(&release, &without_cameras).unwrap();
    scene.assert_runs(NEW);
    assert_eq!(scene.versions().len(), 1);
    fs::remove_file(scene.root().join("current")).unwrap();
    assert_eq!(installation.uninstall().unwrap().notes, [""; 0]);
    assert!(names(&scene.path("bin")).is_empty());
    assert!(!scene.root().exists());
}

/// With a file or a link of somebody else, see also
/// `owners::a_replaced_link_to_the_version_stops_every_change`.
#[test]
fn a_link_to_a_version_that_is_gone() {
    let scene = Scene::with_old();
    fs::rename(scene.active(), scene.path("moved")).unwrap();
    let installation = scene.installation();
    let status = installation.status().unwrap();
    assert!(status.active.unwrap().manifest.is_err());
    told(
        installation.install(&scene.release(NEW), &default()),
        "could not be checked",
    );
    scene.assert_runs(NEW);
}

/// Otherwise the link would make it active again before it was checked.
#[test]
fn a_version_that_is_gone_is_not_active_before_its_check() {
    let scene = Scene::new();
    let installation = scene.installation();
    let release = scene.release(OLD);
    let program = scene.camera_program(OLD, "5.11.10");
    let marker = scene.path("marker");
    let script = fs::read_to_string(&program).unwrap();
    let needs = format!(
        "#!/bin/sh\n[ -e '{}' ] || [ \"$0\" = '{}' ] || exit 1\n",
        marker.display(),
        program.display()
    );
    write_program(&program, script.replacen("#!/bin/sh\n", &needs, 1));
    fs::write(&marker, "").unwrap();
    let options = Options {
        cameras: Cameras::Ready(program),
        ..default()
    };
    installation.install(&release, &options).unwrap();
    fs::rename(scene.active(), scene.path("moved")).unwrap();
    fs::remove_file(&marker).unwrap();
    let before = state(&scene);
    let error = installation.install(&release, &options).unwrap_err();
    assert!(error.to_string().contains("it works there"), "{error}");
    assert!(!scene.root().join("current").exists());
    assert_eq!(state(&scene), before);
    fs::write(&marker, "").unwrap();
    installation.install(&release, &options).unwrap();
    scene.assert_runs(OLD);
}

// Where the commands are: `settings.json`.

#[test]
fn settings_that_cannot_be_read_or_are_missing() {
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

/// The versions still show that there must be commands somewhere.
#[test]
fn missing_settings_without_an_active_version() {
    let scene = Scene::with_old();
    fs::remove_file(scene.root().join("settings.json")).unwrap();
    fs::remove_file(scene.root().join("current")).unwrap();
    let installation = scene.installation();
    let before = state(&scene);
    for change in [
        |installation: &Installation, _: &Path| installation.uninstall(),
        |installation: &Installation, new: &Path| installation.install(new, &default()),
    ] {
        let result = change(&installation, &scene.release(NEW));
        assert!(matches!(result, Err(Error::UnknownCommandDirectory(_))));
        assert_eq!(state(&scene), before);
    }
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

/// What a failed attempt was told is not kept, so the next one can say it right.
#[test]
fn a_wrong_answer_after_missing_settings() {
    let scene = Scene::with_old();
    let installation = scene.installation();
    let settings = scene.root().join("settings.json");
    fs::remove_file(&settings).unwrap();
    let before = state(&scene);
    fs::write(scene.path("file"), "").unwrap();
    for (release, directory) in [
        (scene.release(NEW), scene.path("file/bin")),
        (broken(&scene), scene.path("bin")),
    ] {
        installation
            .install(&release, &commands_in(directory))
            .unwrap_err();
        assert_eq!(state(&scene), before);
    }
    // Nobody knows better if it works.
    let own = scene.path("own");
    told(
        installation.install(&scene.release(NEW), &commands_in(own.clone())),
        &format!("{} had no command", own.display()),
    );
    fs::remove_file(&settings).unwrap();
    installation
        .install(&scene.release(NEW), &commands_in(scene.path("bin")))
        .unwrap();
    installation.uninstall().unwrap();
    assert!(names(&scene.path("bin")).is_empty());
}

#[test]
fn a_directory_for_the_commands_that_is_gone() {
    let scene = Scene::new();
    let installation = scene.installation();
    let old = scene.path("disk/own");
    installation
        .install(&scene.release(OLD), &commands_in(old.clone()))
        .unwrap();
    fs::rename(scene.path("disk"), scene.path("away")).unwrap();
    let current = scene.root().join("current");
    let target = fs::read_link(&current).unwrap();
    // The complete version still shows that there were commands.
    for is_active in [true, false] {
        if !is_active {
            fs::remove_file(&current).unwrap();
        }
        let before = state(&scene);
        let error = installation
            .install(&scene.release(NEW), &default())
            .unwrap_err();
        assert!(matches!(&error, Error::MissingCommandDirectory(path) if *path == old));
        assert!(error.to_string().contains("--command-directory"), "{error}");
        assert_eq!(state(&scene), before);
        assert!(!scene.path("disk").exists());
    }
    symlink(target, &current).unwrap();

    // As the message says.
    let had_none = format!("{} had no command", old.display());
    let result = installation.install(&scene.release(NEW), &commands_in(scene.path("bin")));
    told(result, &had_none);
    scene.assert_runs(NEW);
    // The new directory is in use, so it stays.
    let result = installation.install(&scene.release(NEW), &commands_in(scene.path("own")));
    assert!(matches!(result, Err(Error::OtherCommandDirectory(_))));

    fs::rename(scene.path("bin"), scene.path("away/bin")).unwrap();
    let had_none = format!("{} had no command", scene.path("bin").display());
    told(installation.uninstall(), &had_none);
    assert!(!scene.root().exists());
}

#[test]
fn the_first_installation_names_what_prevents_using_the_command_directory() {
    let scene = Scene::new();
    let installation = scene.installation();
    let release = scene.release(OLD);
    let bin = scene.path("bin");
    let refused = |kind| {
        for result in [
            installation
                .plan_install(&Source::File(release.clone()), &default())
                .map(drop),
            installation.install(&release, &default()).map(drop),
        ] {
            let error = result.unwrap_err();
            assert!(
                matches!(&error, Error::Disk {path, source, ..} if path == &bin && source.kind() == kind),
                "{error}"
            );
        }
        assert!(!scene.root().exists());
    };
    fs::write(&bin, "mine").unwrap();
    refused(io::ErrorKind::NotADirectory);
    assert_eq!(fs::read_to_string(&bin).unwrap(), "mine");
    fs::rename(&bin, scene.path("file")).unwrap();
    let disk = scene.path("disk");
    symlink(&disk, &bin).unwrap();
    refused(io::ErrorKind::NotFound);
    assert_eq!(fs::read_link(&bin).unwrap(), disk);
    fs::create_dir(&disk).unwrap();
    fs::set_permissions(&disk, fs::Permissions::from_mode(0o000)).unwrap();
    refused(io::ErrorKind::PermissionDenied);
    fs::set_permissions(&disk, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Each message leads to something that works.
#[test]
fn a_directory_for_the_commands_that_cannot_be_read() {
    let block: [fn(&Scene); 2] = [
        |scene| {
            let closed = fs::Permissions::from_mode(0o000);
            fs::set_permissions(scene.path("disk"), closed).unwrap();
        },
        |scene| {
            fs::remove_dir_all(scene.path("disk/own")).unwrap();
            fs::write(scene.path("disk/own"), "").unwrap();
        },
    ];
    for block in block {
        for is_active in [true, false] {
            let scene = Scene::new();
            let installation = scene.installation();
            let old = scene.path("disk/own");
            installation
                .install(&scene.release(OLD), &commands_in(old.clone()))
                .unwrap();
            block(&scene);
            if !is_active {
                fs::remove_file(scene.root().join("current")).unwrap();
            }
            let before = state(&scene);
            let error = installation
                .install(&scene.release(NEW), &default())
                .unwrap_err();
            assert!(matches!(&error, Error::MissingCommandDirectory(path) if *path == old));
            assert_eq!(state(&scene), before);
            let problem = installation.status().unwrap().problem;
            assert_eq!(problem.is_some(), is_active);

            let unread = format!("{} cannot be read", old.display());
            let named = commands_in(scene.path("bin"));
            told(installation.install(&scene.release(NEW), &named), &unread);
            scene.assert_runs(NEW);
            assert_eq!(installation.uninstall().unwrap().notes, [""; 0]);

            fs::set_permissions(scene.path("disk"), fs::Permissions::from_mode(0o755)).unwrap();
            fs::remove_dir_all(scene.path("disk")).unwrap();
            installation
                .install(&scene.release(OLD), &commands_in(old.clone()))
                .unwrap();
            block(&scene);
            told(installation.uninstall(), &unread);
            assert!(!scene.root().exists());
            fs::set_permissions(scene.path("disk"), fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
}

#[test]
fn the_usual_directory_can_be_a_link_to_a_disk_that_is_not_mounted() {
    let scene = Scene::new();
    let disk = scene.path("disk");
    fs::create_dir(&disk).unwrap();
    symlink(&disk, scene.path("bin")).unwrap();
    let installation = scene.installation();
    installation
        .install(&scene.release(OLD), &default())
        .unwrap();
    fs::rename(&disk, scene.path("away")).unwrap();
    let before = state(&scene);
    let error = installation
        .install(&scene.release(NEW), &default())
        .unwrap_err();
    assert!(
        matches!(error, Error::MissingCommandDirectory(_)),
        "{error}"
    );
    assert_eq!(state(&scene), before);
    fs::rename(scene.path("away"), &disk).unwrap();
    installation
        .install(&scene.release(NEW), &default())
        .unwrap();
    scene.assert_runs(NEW);
}

/// Its names can be read, but not what they are.
#[test]
fn a_directory_whose_commands_cannot_be_examined() {
    let scene = Scene::with_old();
    let bin = scene.path("bin");
    let set_mode = |mode| fs::set_permissions(&bin, fs::Permissions::from_mode(mode)).unwrap();
    set_mode(0o400);
    let installation = scene.installation();
    let update = installation.install(&scene.release(NEW), &default());
    let status = installation.status();
    let change = installation.uninstall();
    set_mode(0o755);
    let notes = change.unwrap().notes;
    assert!(matches!(update, Err(Error::MissingCommandDirectory(_))));
    assert!(status.unwrap().problem.is_some());
    assert_eq!(names(&bin).len(), 2);
    let unread = format!("{} cannot be read", bin.display());
    assert!(notes.iter().any(|note| note.contains(&unread)), "{notes:?}");
    assert!(!notes.iter().any(|note| note.contains("had no command")));
}

#[test]
fn the_default_directory_for_the_commands_is_created_again() {
    let scene = Scene::with_old();
    fs::remove_dir_all(scene.path("bin")).unwrap();
    let installation = scene.installation();
    assert!(installation.status().unwrap().problem.is_none());
    told(
        installation.install(&scene.release(NEW), &default()),
        "had no command",
    );
    scene.assert_runs(NEW);
}

/// As after an attempt that was told a wrong directory and killed.
#[test]
fn a_directory_for_the_commands_that_is_the_wrong_one() {
    let wrong = || {
        let scene = Scene::with_old();
        let settings = scene.root().join("settings.json");
        let text = fs::read_to_string(&settings).unwrap();
        let (bin, own) = (scene.path("bin"), scene.path("own"));
        fs::create_dir(&own).unwrap();
        let text = text.replace(bin.to_str().unwrap(), own.to_str().unwrap());
        fs::write(&settings, text).unwrap();
        let had_none = format!("{} had no command", own.display());
        (scene, had_none)
    };
    let (scene, had_none) = wrong();
    let change = scene
        .installation()
        .install(&scene.release(NEW), &default());
    told(change, &had_none);
    for is_active in [true, false] {
        let (scene, had_none) = wrong();
        if !is_active {
            fs::remove_file(scene.root().join("current")).unwrap();
        }
        told(scene.installation().uninstall(), &had_none);
    }
}

/// Otherwise they would be missing for a version that is complete.
#[test]
fn settings_of_a_first_version_that_stays_after_a_failure() {
    for is_held in [true, false] {
        let scene = Scene::new();
        let program = Arc::new(Mutex::new(None));
        let gate = gate_when(
            |step, path| step == Step::Rename && path.ends_with("current"),
            {
                let (program, versions) = (program.clone(), scene.root().join("versions"));
                move || {
                    if is_held {
                        let version = fs::File::open(versions.join(&names(&versions)[0]))?;
                        version.lock_shared()?;
                        *program.lock().unwrap() = Some(version);
                    }
                    Err(io::ErrorKind::StorageFull.into())
                }
            },
        );
        Scene::with_gate(scene.home.path(), gate)
            .install(&scene.release(OLD), &default())
            .unwrap_err();
        assert_eq!(scene.root().exists(), is_held);
        *program.lock().unwrap() = None;
        let installation = scene.installation();
        installation
            .install(&scene.release(NEW), &default())
            .unwrap();
        scene.assert_runs(NEW);
        assert_eq!(scene.versions().len(), 1);
    }
}

/// Also what is left of an installation is not removed by an attempt that fails.
#[test]
fn a_failed_attempt_leaves_the_facts_that_are_left() {
    let lose: [fn(&Scene); 3] = [
        // Another directory is named, so the settings were changed.
        |scene| fs::remove_dir_all(scene.path("bin")).unwrap(),
        // Only the settings are left.
        |scene| {
            fs::remove_file(scene.root().join("current")).unwrap();
            fs::remove_dir_all(scene.root().join("versions")).unwrap();
            fs::remove_dir_all(scene.path("bin")).unwrap();
        },
        // Only the link to the active version is left.
        |scene| {
            fs::remove_file(scene.root().join("settings.json")).unwrap();
            fs::remove_dir_all(scene.root().join("versions")).unwrap();
        },
    ];
    for lose in lose {
        let scene = Scene::with_old();
        fs::create_dir(scene.path("own")).unwrap();
        lose(&scene);
        fs::create_dir_all(scene.root().join("versions")).unwrap();
        let before = state(&scene);
        let gate = gate_when(
            |step, path| step == Step::Rename && path.ends_with("current"),
            || Err(io::ErrorKind::StorageFull.into()),
        );
        Scene::with_gate(scene.home.path(), gate)
            .install(&scene.release(NEW), &commands_in(scene.path("own")))
            .unwrap_err();
        let after = state(&scene);
        // An empty directory says nothing.
        let without = |state: Vec<(PathBuf, String)>| -> Vec<_> {
            let is_empty = |path: &Path| path.ends_with("versions");
            state
                .into_iter()
                .filter(|(path, _)| !is_empty(path))
                .collect()
        };
        assert_eq!(without(after), without(before));
    }
}

/// The links still lead to the old place, where another installation can be.
#[test]
fn a_home_with_another_path() {
    let scene = Scene::with_old();
    let moved = Scene::new();
    for name in ["data", "bin"] {
        fs::rename(scene.path(name), moved.path(name)).unwrap();
    }
    let release = moved.release(NEW);
    let installation = moved.installation();
    let error = installation.install(&release, &default()).unwrap_err();
    assert!(
        matches!(error, Error::MissingCommandDirectory(_)),
        "{error}"
    );
    let options = commands_in(moved.path("bin"));
    let error = installation.install(&release, &options).unwrap_err();
    let error = error.to_string();
    assert!(
        error.contains("which is missing. Choose another"),
        "{error}"
    );
    assert!(error.contains("move it away"), "{error}");
    for name in names(&moved.path("bin")) {
        fs::remove_file(moved.path("bin").join(name)).unwrap();
    }
    installation.install(&release, &options).unwrap();
    moved.assert_runs(NEW);
    assert_eq!(installation.uninstall().unwrap().notes, [""; 0]);
}

// Which commands there are: the links themselves.

#[test]
fn missing_commands() {
    let scene = Scene::with_old();
    let installation = scene.installation();
    let remove = || {
        for name in names(&scene.path("bin")) {
            fs::remove_file(scene.path("bin").join(name)).unwrap();
        }
    };
    remove();
    let commands = installation.status().unwrap().commands;
    assert!(commands.iter().all(|(_, owner)| *owner == Owner::Nobody));
    installation
        .install(&scene.release(OLD), &default())
        .unwrap();
    scene.assert_runs(OLD);
    remove();
    let had_none = format!("{} had no command", scene.path("bin").display());
    told(installation.uninstall(), &had_none);
}

// Which channel updates come from, whether the computer has cameras and which lines
// the startup files got: `settings.json`. For the lines see also
// `shells::lines_that_only_lost_settings_knew_are_named` and
// `shells::lines_that_a_person_changed_stay`, for the channel
// `channels::a_change_of_the_channel_is_remembered`.

#[test]
fn a_missing_channel_and_missing_cameras() {
    let scene = Scene::new();
    let installation = scene.installation();
    let with_cameras = Options {
        cameras: Cameras::Ready(scene.camera_program(OLD, "5.11.10")),
        channel: Some(Channel::Stable),
        ..default()
    };
    installation
        .install(&scene.release(OLD), &with_cameras)
        .unwrap();
    fs::remove_file(scene.root().join("settings.json")).unwrap();
    let before = state(&scene);
    // The camera program would be lost.
    let options = commands_in(scene.path("bin"));
    let error = installation
        .install(&scene.release(NEW), &options)
        .unwrap_err();
    assert!(error.to_string().contains("camera program"), "{error}");
    assert_eq!(state(&scene), before);

    let without_cameras = Options {
        cameras: Cameras::No,
        ..options
    };
    installation
        .install(&scene.release(NEW), &without_cameras)
        .unwrap();
    assert!(!installation.status().unwrap().cameras);
    let error = installation.update(None, &default()).unwrap_err();
    assert!(error.to_string().contains("--channel"), "{error}");
}

#[test]
fn a_repair_after_missing_facts() {
    let scene = Scene::with_old();
    let installation = scene.installation();
    let version = scene.versions();
    let current = scene.root().join("current");
    fs::remove_file(&current).unwrap();
    let plan = installation.plan_repair().unwrap();
    assert!(plan[0].contains("active again"), "{plan:?}");
    assert!(!current.is_symlink());
    told(installation.repair(), "active again");
    scene.assert_runs(OLD);
    assert_eq!(scene.versions(), version);

    // The usual directory is created again.
    fs::remove_dir_all(scene.path("bin")).unwrap();
    assert!(installation.plan_repair().unwrap()[0].contains("create"));
    installation.repair().unwrap();
    scene.assert_runs(OLD);
    installation.uninstall().unwrap();

    // Creating another one again would hide that it was only not mounted.
    installation
        .install(&scene.release(OLD), &commands_in(scene.path("own")))
        .unwrap();
    fs::rename(scene.path("own"), scene.path("away")).unwrap();
    let plan = installation.plan_repair().map(drop);
    for result in [plan, installation.repair().map(drop)] {
        let error = result.unwrap_err();
        assert!(matches!(error, Error::MissingCommandDirectory(_)));
    }
    assert!(!scene.path("own").exists());
    let plan = installation.plan_uninstall().unwrap();
    let had_none = format!("{} had no command", scene.path("own").display());
    assert!(plan.iter().any(|step| step.contains(&had_none)), "{plan:?}");
}

/// Then the settings are the only ones that still know them.
#[test]
fn commands_that_a_failed_installation_cannot_remove() {
    let scene = Scene::new();
    let command = scene.path("own/cam-recorder");
    let error = fail_switch(&scene, &scene.path("own")).to_string();
    assert_eq!(names(&scene.path("own")), ["cam-recorder"]);
    let named = format!("{} could not be removed", command.display());
    assert!(error.contains(&named), "{error}");
    let installation = scene.installation();
    assert_eq!(installation.uninstall().unwrap().notes, [""; 0]);
    assert!(names(&scene.path("own")).is_empty());
    assert!(!scene.root().exists());
}

// What an installer left that was ended early: the names and permissions.

#[test]
fn unfinished_settings_are_removed_by_the_next_installation() {
    let scene = Scene::with_old();
    let settings = scene.root().join("settings.json");
    let unfinished = Disk::unfinished(&settings);
    fs::copy(&settings, &unfinished).unwrap();
    scene
        .installation()
        .install(&scene.release(NEW), &default())
        .unwrap();
    assert!(!unfinished.exists());
}

/// The file is not finished before it is compared, so it is known afterwards.
#[test]
fn a_program_that_changes_while_it_is_copied() {
    for is_first in [true, false] {
        let scene = if is_first {
            Scene::new()
        } else {
            Scene::with_old()
        };
        let program = scene.camera_program(NEW, "5.11.10");
        let release = scene.release(NEW);
        for source in [program.clone(), release.join("cam-recorder")] {
            let intact = fs::read(&source).unwrap();
            let before = state(&scene);
            let copy = if source == program {
                CAMERA_PROGRAM
            } else {
                "cam-recorder"
            };
            let gate = gate_when(
                move |step, path| step == Step::CreateFile && path.ends_with(copy),
                {
                    let source = source.clone();
                    move || {
                        let mut text = fs::read(&source)?;
                        text.push(b'\n');
                        fs::write(&source, text)
                    }
                },
            );
            let options = Options {
                cameras: Cameras::Ready(program.clone()),
                ..default()
            };
            Scene::with_gate(scene.home.path(), gate)
                .install(&release, &options)
                .unwrap_err();
            assert_eq!(state(&scene), before);
            fs::write(&source, intact).unwrap();
        }
    }
}

#[test]
fn a_failure_after_writing_lost_settings_leaves_them_missing() {
    let scene = Scene::with_old();
    let path = scene.root().join("settings.json");
    fs::remove_file(&path).unwrap();
    let gate = gate_when(
        |step, path| step == Step::Rename && path.ends_with("current"),
        {
            let path = path.clone();
            move || {
                assert!(path.exists());
                Err(io::ErrorKind::StorageFull.into())
            }
        },
    );
    let error = Scene::with_gate(scene.home.path(), gate)
        .install(&scene.release(NEW), &commands_in(scene.path("bin")))
        .unwrap_err();
    assert!(matches!(error, Error::Disk { .. }), "{error}");
    assert!(!path.exists());
    scene.assert_runs(OLD);
}

/// Failure after the commands have been created, before the new version is active.
fn fail_switch(scene: &Scene, directory: &Path) -> Error {
    let command = directory.join("cam-recorder");
    let gate: Gate = Arc::new(move |step, path| {
        if step == Step::Rename && path.ends_with("current")
            || step == Step::Remove && path == command
        {
            return Err(io::ErrorKind::StorageFull.into());
        }
        Ok(())
    });
    Scene::with_gate(scene.home.path(), gate)
        .install(&scene.release(NEW), &commands_in(directory.to_owned()))
        .unwrap_err()
}

#[test]
fn a_failed_move_does_not_forget_a_new_command() {
    let scene = Scene::with_old();
    fs::rename(scene.path("bin"), scene.path("away")).unwrap();
    let own = scene.path("own");
    let error = fail_switch(&scene, &own);
    assert!(
        error.to_string().contains("could not be removed"),
        "{error}"
    );
    assert_eq!(names(&own), ["cam-recorder"]);
    scene.installation().uninstall().unwrap();
    assert!(names(&own).is_empty());
}

#[test]
fn a_failed_first_installation_still_needs_the_disk_with_its_commands() {
    let scene = Scene::new();
    let own = scene.path("disk/own");
    fail_switch(&scene, &own);
    assert_eq!(names(&own), ["cam-recorder"]);
    fs::rename(scene.path("disk"), scene.path("away")).unwrap();
    let result = scene
        .installation()
        .install(&scene.release(NEW), &default());
    assert!(
        matches!(result, Err(Error::MissingCommandDirectory(_))),
        "{result:?}"
    );
    assert!(!scene.path("disk").exists());
    told(scene.installation().uninstall(), "had no command");
}

#[test]
fn a_command_that_cannot_be_examined_is_reported() {
    let scene = Scene::new();
    let bin = scene.path("bin");
    let gate = gate_when(
        |step, path| step == Step::Rename && path.ends_with("current"),
        {
            let bin = bin.clone();
            move || {
                fs::set_permissions(&bin, fs::Permissions::from_mode(0o400))?;
                Err(io::ErrorKind::StorageFull.into())
            }
        },
    );
    let result = Scene::with_gate(scene.home.path(), gate).install(&scene.release(NEW), &default());
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    let error = result.unwrap_err().to_string();
    for name in ["cam-recorder", "cam-recorder-viewer"] {
        assert!(
            error.contains(&format!("{name} could not be removed")),
            "{error}"
        );
    }
    scene.installation().uninstall().unwrap();
    assert!(names(&bin).is_empty());
}

#[test]
fn an_interrupted_move_still_names_the_old_command_directory() {
    let scene = Scene::with_old();
    let old = scene.path("bin");
    fs::rename(&old, scene.path("away")).unwrap();
    let gate = stop_at(|step, path| step == Step::Rename && path.ends_with("current"));
    let own = scene.path("own");
    Scene::with_gate(scene.home.path(), gate)
        .install(&scene.release(NEW), &commands_in(own.clone()))
        .unwrap_err();
    assert_eq!(names(&own).len(), 2);
    let installation = scene.installation();
    for notes in [
        installation.plan_uninstall().unwrap(),
        installation.uninstall().unwrap().notes,
    ] {
        assert!(
            notes
                .iter()
                .any(|note| note.contains(old.to_str().unwrap())),
            "{notes:?}"
        );
    }
    assert!(names(&own).is_empty());
}

#[test]
fn repeated_interruptions_before_the_first_link_keep_the_old_directory() {
    let scene = Scene::with_old();
    let old = scene.path("bin");
    fs::rename(&old, scene.path("away")).unwrap();
    let options = commands_in(scene.path("own"));
    let release = scene.release(NEW);
    for _ in 0..2 {
        let gate =
            stop_at(|step, path| step == Step::CreateLink && path.ends_with("own/cam-recorder"));
        Scene::with_gate(scene.home.path(), gate)
            .install(&release, &options)
            .unwrap_err();
    }
    let installation = scene.installation();
    let plan = installation
        .plan_install(&Source::File(release.clone()), &options)
        .unwrap();
    let change = installation.install(&release, &options).unwrap();
    for notes in [plan, change.notes] {
        assert!(
            notes
                .iter()
                .any(|note| note.contains(old.to_str().unwrap())),
            "{notes:?}"
        );
    }
    assert!(
        installation
            .uninstall()
            .unwrap()
            .notes
            .iter()
            .all(|note| !note.contains(old.to_str().unwrap()))
    );
}
