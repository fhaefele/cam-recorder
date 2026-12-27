//! Commands and files that belong to somebody else.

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
