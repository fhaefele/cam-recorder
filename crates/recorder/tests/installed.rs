//! The recorder as a part of an installation.
#![cfg(target_os = "linux")]

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use cam_recorder_install::{
    Installation, Options, Shell, ShellSetup,
    manifest::{FileRecord, MANIFEST, Manifest},
};

#[path = "../../cli/tests/support/installed.rs"]
mod installed;

const RELEASE: &str = "CAM_RECORDER_TEST_RELEASE";

#[test]
fn an_update_cannot_delete_the_version_that_runs() {
    installed::keeps_its_version(env!("CARGO_BIN_EXE_cam-recorder"));
}

/// Nothing of the operator who runs the tests, and no network.
fn in_home(program: impl AsRef<Path>, home: &Path) -> Command {
    let mut command = Command::new(program.as_ref());
    command
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("TERM", "dumb")
        .env("TMPDIR", home)
        .env("CAM_RECORDER_GITHUB_API", "http://127.0.0.1:9")
        .stdin(Stdio::null());
    command
}

fn text(output: &Output) -> &str {
    assert!(output.stderr.is_empty(), "{output:?}");
    std::str::from_utf8(&output.stdout).unwrap()
}

/// A release with only the recorder, which names no commit in a build for tests.
fn release(directory: &Path) -> PathBuf {
    let release = directory.join("release");
    fs::create_dir(&release).unwrap();
    let program = release.join("cam-recorder");
    // It is not started, only its copies are.
    fs::copy(env!("CARGO_BIN_EXE_cam-recorder"), &program).unwrap();
    let files = [("cam-recorder".to_owned(), FileRecord::of(&program).unwrap())];
    let version = env!("CARGO_PKG_VERSION");
    let manifest = Manifest::new(version, &"0".repeat(40), files.into()).unwrap();
    fs::write(release.join(MANIFEST), manifest.to_bytes()).unwrap();
    release
}

#[test]
fn an_installed_recorder_looks_after_itself() {
    if let Some(release) = env::var_os(RELEASE) {
        let setup = |shell| ShellSetup {
            shell,
            completion: true,
            search_path: true,
        };
        let options = Options {
            shells: Shell::ALL.map(setup).to_vec(),
            ..Options::default()
        };
        let installation = Installation::of_this_user().unwrap();
        installation.install(Path::new(&release), &options).unwrap();
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("operator's home");
    fs::create_dir(&home).unwrap();
    let recording = home.join("recording.h5");
    fs::write(&recording, "precious").unwrap();
    let release = release(directory.path());
    let done = in_home(env::current_exe().unwrap(), &home)
        .args(["--exact", "an_installed_recorder_looks_after_itself"])
        .env(RELEASE, &release)
        .output()
        .unwrap();
    assert!(done.status.success(), "{done:?}");

    let command = home.join(".local/bin/cam-recorder");
    let run = |arguments: &[&str]| {
        let mut command = in_home(&command, &home);
        command.arg("self").args(arguments).output().unwrap()
    };
    let refused = |arguments: &[&str], problem: &str| {
        let output = run(arguments);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.starts_with("cam-recorder self: error: "), "{error}");
        assert!(error.contains(problem), "{error}");
    };
    let status = run(&["status"]);
    let state = text(&status);
    assert!(status.status.success(), "{state}");
    assert!(
        state.contains("all programs are from this commit"),
        "{state}"
    );
    assert!(state.contains("bash: set up in"), "{state}");
    // It does not count itself as a program that runs.
    assert!(!state.contains("running: "), "{state}");

    // It says how to get cameras, and uses no program that is not its own.
    // The unpacked release can shadow the installed recorder.
    let bin = command.parent().unwrap();
    // Quote each piece separately, including any apostrophes from TMPDIR.
    let absolute = command
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .split('\'')
        .map(|piece| format!("'{piece}'"))
        .collect::<Vec<_>>()
        .join(r"\'");
    for (search, hint) in [
        ([bin, release.as_path()], "cam-recorder"),
        ([release.as_path(), bin], absolute.as_str()),
    ] {
        let output = in_home(&command, &home)
            .arg("list")
            .env("PATH", env::join_paths(search).unwrap())
            .env("CAM_RECORDER_CAMERA_PROGRAM", release.join("cam-recorder"))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(
            error.contains(&format!("`{hint} self update --cameras`")),
            "{error}"
        );
    }

    // The shells find it and know its own commands.
    for (shell, question) in [
        ("bash", "complete -p cam-recorder; type -P cam-recorder"),
        ("zsh", "print $_comps[cam-recorder]; whence -p cam-recorder"),
        (
            "fish",
            "complete -C 'cam-recorder rec'; type -p cam-recorder",
        ),
    ] {
        let started = in_home(shell, &home).args(["-i", "-c", question]).output();
        let Ok(started) = started else {
            continue;
        };
        let answer = String::from_utf8(started.stdout).unwrap();
        assert!(
            answer.contains(&*command.to_string_lossy()),
            "{shell}: {answer}"
        );
        let known = ["_cam-recorder", "record"];
        assert!(
            known.iter().any(|word| answer.contains(word)),
            "{shell}: {answer}"
        );
    }

    fs::remove_file(&command).unwrap();
    let program = home.join(".local/share/cam-recorder-install/current/cam-recorder");
    let repaired = in_home(program, &home).args(["self", "repair"]).output();
    assert!(text(&repaired.unwrap()).contains("is there again"));
    refused(&["update"], "--channel");
    refused(
        &["update", "--channel", "main", "--version", "1.0.0"],
        "names a release",
    );
    refused(&["uninstall", "--non-interactive"], "Pass --yes");
    let plan = run(&["uninstall", "--dry-run"]);
    assert!(text(&plan).contains("would remove"), "{plan:?}");
    assert!(command.exists());

    assert_eq!(text(&run(&["uninstall", "--yes"])), "active: none\n");
    assert!(!command.exists() && !home.join(".local/share/cam-recorder-install").exists());
    assert!(!home.join(".bashrc").exists() && !home.join(".zshrc").exists());
    assert_eq!(fs::read(&recording).unwrap(), b"precious");
}
