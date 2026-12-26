//! Commands that belong to somebody else.

use super::*;

const REPLACE: Options = Options {
    camera_program: None,
    without_camera_program: false,
    replace_python: true,
};

fn assert_python(scene: &Scene) {
    for name in ["cam-recorder", "cam-recorder-viewer"] {
        assert_eq!(scene.runs(name), "Python");
        let program = scene.path("uv/tools/cam-recorder/bin").join(name);
        assert_eq!(
            fs::read_link(scene.path("bin").join(name)).unwrap(),
            program
        );
    }
}

#[test]
fn the_python_recorder_is_named_and_kept() {
    let scene = Scene::new();
    let tool = scene.python();
    let error = scene
        .installation()
        .install(&scene.release(NEW), &Options::default())
        .unwrap_err();
    let text = error.to_string();
    assert!(text.contains("Python recorder that uv installed"), "{text}");
    assert!(text.contains(tool.to_str().unwrap()), "{text}");
    assert_python(&scene);
    let status = scene.installation().status().unwrap();
    assert!(status.active.is_none());
}

#[test]
fn the_python_recorder_comes_back_with_one_command() {
    let scene = Scene::new();
    scene.python();
    let installation = scene.installation();
    installation.install(&scene.release(OLD), &REPLACE).unwrap();
    scene.assert_runs(OLD);
    // Once they are replaced, updates need no option.
    let release = scene.release(NEW);
    installation.install(&release, &Options::default()).unwrap();
    scene.assert_runs(NEW);

    installation.use_python().unwrap();
    assert_python(&scene);
    let error = installation.roll_back().unwrap_err();
    assert!(matches!(error, Error::ForeignCommand { .. }), "{error}");
    assert_python(&scene);
    installation.use_python().unwrap();

    installation.use_native().unwrap();
    scene.assert_runs(NEW);
    installation.roll_back().unwrap();
    scene.assert_runs(OLD);
    installation.remove().unwrap();
    assert_python(&scene);
    assert!(!scene.root().exists());
}

#[test]
fn a_python_recorder_that_is_gone_is_not_restored() {
    let scene = Scene::new();
    let tool = scene.python();
    let installation = scene.installation();
    installation.install(&scene.release(NEW), &REPLACE).unwrap();
    // As `uv tool uninstall` does, which also removes the commands.
    fs::remove_dir_all(tool).unwrap();
    let error = installation.use_python().unwrap_err();
    assert!(matches!(error, Error::PythonRecorderGone(_)), "{error}");
    scene.assert_runs(NEW);
    for name in ["cam-recorder", "cam-recorder-viewer"] {
        fs::remove_file(scene.path("bin").join(name)).unwrap();
    }
    installation.use_native().unwrap();
    scene.assert_runs(NEW);
    installation.remove().unwrap();
    assert!(names(&scene.path("bin")).is_empty());
}

#[test]
fn without_a_replaced_python_recorder_there_is_none_to_go_back_to() {
    let scene = Scene::with_old();
    let error = scene.installation().use_python().unwrap_err();
    assert!(matches!(error, Error::NoPythonRecorder), "{error}");
    scene.assert_runs(OLD);
}

#[test]
fn other_programs_are_never_replaced() {
    type Create = fn(&Scene, &Path);
    let cases: [(&str, Create); 5] = [
        ("it is a file", |_, path| write_program(path, "#!/bin/sh\n")),
        ("it is a directory", |_, path| {
            fs::create_dir(path).unwrap();
        }),
        ("which is missing", |scene, path| {
            symlink(scene.path("nowhere"), path).unwrap();
        }),
        ("the uv tool in", |scene, path| {
            let tool = scene.path("uv/tools/other");
            fs::create_dir_all(tool.join("bin")).unwrap();
            fs::write(tool.join("uv-receipt.toml"), "").unwrap();
            write_program(&tool.join("bin/cam-recorder-viewer"), "#!/bin/sh\n");
            symlink(tool.join("bin/cam-recorder-viewer"), path).unwrap();
        }),
        (
            "another installation of cam-recorder in /elsewhere/cam-recorder",
            |_, path| {
                symlink(
                    "/elsewhere/cam-recorder/current/programs/cam-recorder-viewer",
                    path,
                )
                .unwrap();
            },
        ),
    ];
    for (owner, create) in cases {
        let scene = Scene::new();
        fs::create_dir(scene.path("bin")).unwrap();
        let path = scene.path("bin/cam-recorder-viewer");
        create(&scene, &path);
        let before = path.symlink_metadata().unwrap();
        let error = scene
            .installation()
            .install(&scene.release(NEW), &REPLACE)
            .expect_err(owner);
        assert!(error.to_string().contains(owner), "{error}");
        assert_eq!(names(&scene.path("bin")), ["cam-recorder-viewer"]);
        let after = path.symlink_metadata().unwrap();
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
    }
}
