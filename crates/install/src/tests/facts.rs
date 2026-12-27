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
        cameras: Cameras::Ready(scene.camera_program(OLD, "5.11")),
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
    let before = scene.versions();
    for result in [
        installation.uninstall(),
        installation.install(&scene.release(NEW), &default()),
    ] {
        assert!(matches!(result, Err(Error::UnknownCommandDirectory(_))));
        assert_eq!(names(&scene.path("bin")).len(), 2);
        assert_eq!(scene.versions(), before);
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
    let before = state(&scene);
    let error = installation
        .install(&scene.release(NEW), &default())
        .unwrap_err();
    assert!(matches!(&error, Error::MissingCommandDirectory(path) if *path == old));
    assert!(error.to_string().contains("--command-directory"), "{error}");
    assert_eq!(state(&scene), before);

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
        cameras: Cameras::Ready(scene.camera_program(OLD, "5.11")),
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

    // Creating the directory again would hide that it was only not mounted.
    fs::rename(scene.path("bin"), scene.path("away")).unwrap();
    let plan = installation.plan_repair().map(drop);
    for result in [plan, installation.repair().map(drop)] {
        let error = result.unwrap_err();
        assert!(matches!(error, Error::MissingCommandDirectory(_)));
    }
    assert!(!scene.path("bin").exists());
    let plan = installation.plan_uninstall().unwrap();
    let had_none = format!("{} had no command", scene.path("bin").display());
    assert!(plan.iter().any(|step| step.contains(&had_none)), "{plan:?}");
}

// What an installer left that was ended early: the names and permissions.

/// The file is not finished before it is compared, so it is known afterwards.
#[test]
fn a_program_that_changes_while_it_is_copied() {
    for is_first in [true, false] {
        let scene = if is_first {
            Scene::new()
        } else {
            Scene::with_old()
        };
        let program = scene.camera_program(NEW, "5.11");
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
