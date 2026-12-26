//! The two programs of this crate, from the archive to the commands.
//!
//! The recorder does not matter here, so the installer stands in for the viewer
//! as well. Both print their name and version.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const INSTALLER: &str = env!("CARGO_BIN_EXE_cam-recorder-install");
const PACKAGER: &str = env!("CARGO_BIN_EXE_cam-recorder-package");

fn package(output: &Path, commit: &str, programs: &[&Path]) -> Output {
    Command::new(PACKAGER)
        .args(["--commit", &commit.repeat(40), "--output"])
        .arg(output)
        .args(programs)
        .output()
        .unwrap()
}

/// The path of a new archive with the installer.
fn archive(output: &Path, commit: &str) -> PathBuf {
    let done = package(output, commit, &[Path::new(INSTALLER)]);
    assert!(done.status.success(), "{done:?}");
    PathBuf::from(String::from_utf8(done.stdout).unwrap().trim())
}

fn error(output: &Output) -> String {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    String::from_utf8(output.stderr.clone()).unwrap()
}

#[test]
fn equal_programs_give_equal_archives() {
    let directories = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let [first, second] = directories
        .each_ref()
        .map(|directory| fs::read(archive(directory.path(), "a")).unwrap());
    assert!(first == second);
}

#[test]
fn nothing_of_the_vendor_gets_into_an_archive() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("output");
    fs::create_dir(&output).unwrap();
    let refused = |name: &str, addition: &[u8], problem: &str| {
        let program = directory.path().join(name);
        let mut content = fs::read(INSTALLER).unwrap();
        content.extend(addition);
        fs::write(&program, content).unwrap();
        let error = error(&package(&output, "a", &[&program]));
        assert!(error.contains(problem), "{error}");
    };
    refused(
        "cam-recorder-install",
        b"libfglib5.so\0",
        "uses the camera SDK",
    );
    refused("cam-recorder-install", b"_Fg_Init\0", "uses the camera SDK");
    refused(
        "cam-recorder-framegrabber",
        b"",
        "only built where it is used",
    );
    refused("libfglib5.so", b"", "not a program of cam-recorder");
    assert_eq!(fs::read_dir(&output).unwrap().count(), 0);
}

#[test]
fn the_installer_prints_its_version() {
    let output = Command::new(INSTALLER).arg("--version").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let expected = concat!("cam-recorder-install ", env!("CARGO_PKG_VERSION"), "\n");
    assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
}

#[cfg(not(target_os = "linux"))]
#[test]
fn installing_is_refused_with_a_way_out() {
    for arguments in [
        &["install", "release.tar.gz", "--replace-python"][..],
        &["status"],
        &[],
    ] {
        let output = Command::new(INSTALLER).args(arguments).output().unwrap();
        let error = error(&output);
        assert!(
            error.contains("only cam-recorder-viewer is available"),
            "{error}"
        );
    }
}

#[cfg(target_os = "linux")]
mod installed {
    use super::*;

    fn installer(program: impl AsRef<Path>, home: &Path) -> Command {
        let mut command = Command::new(program.as_ref());
        command
            .env("HOME", home)
            .env_remove("XDG_DATA_HOME")
            .env("PATH", home.join(".local/bin"));
        command
    }

    fn text(output: &Output) -> String {
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        String::from_utf8(output.stdout.clone()).unwrap()
    }

    #[test]
    fn an_operator_installs_updates_goes_back_and_removes() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let (old, new) = (
            archive(directory.path(), "a"),
            archive(directory.path(), "b"),
        );
        let install = |archive: &Path| {
            installer(INSTALLER, &home)
                .arg("install")
                .arg(archive)
                .output()
                .unwrap()
        };
        let commits = |output: &Output| {
            text(output)
                .lines()
                .take(2)
                .map(|line| line.split('-').nth(2).unwrap_or("none").to_owned())
                .collect::<Vec<_>>()
        };
        let [a, b] = ["a", "b"].map(|commit| commit.repeat(12));
        let none = "none".to_owned();
        assert_eq!(commits(&install(&old)), [a.clone(), none]);
        assert_eq!(commits(&install(&new)), [b.clone(), a.clone()]);

        // From here on with the command that was installed.
        let command = home.join(".local/bin/cam-recorder-install");
        let run = |argument: &str| installer(&command, &home).arg(argument).output().unwrap();
        assert_eq!(commits(&run("rollback")), [a.clone(), b.clone()]);
        let status = text(&run("status"));
        assert!(
            status.contains(&format!("commit {}", "a".repeat(40))),
            "{status}"
        );
        assert!(status.contains("belongs to this installation"), "{status}");
        assert_eq!(commits(&run("rollback")), [b, a]);
        text(&run("remove"));
        assert!(!command.exists());
        assert!(!home.join(".local/share/cam-recorder").exists());
    }

    #[test]
    fn a_foreign_command_is_refused_with_one_line() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let commands = home.join(".local/bin");
        fs::create_dir_all(&commands).unwrap();
        fs::write(commands.join("cam-recorder-install"), "mine").unwrap();
        let refused = installer(INSTALLER, &home)
            .arg("install")
            .arg(archive(directory.path(), "a"))
            .output()
            .unwrap();
        let error = error(&refused);
        assert!(error.contains("belongs to another program"), "{error}");
        assert!(error.ends_with("Nothing was changed\n"), "{error}");
        assert_eq!(error.lines().count(), 1);
    }

    #[test]
    fn installations_at_the_same_time_leave_one_complete_version() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let archives = ["a", "b"].map(|commit| archive(directory.path(), commit));
        let children: Vec<_> = archives
            .iter()
            .cycle()
            .take(8)
            .map(|archive| {
                installer(INSTALLER, &home)
                    .arg("install")
                    .arg(archive)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        let mut installed = 0;
        for child in children {
            let output = child.wait_with_output().unwrap();
            if output.status.success() {
                installed += 1;
            } else {
                let error = error(&output);
                assert!(error.contains("another process is changing"), "{error}");
            }
        }
        assert!(installed > 0);
        let command = home.join(".local/bin/cam-recorder-install");
        text(&installer(command, &home).arg("status").output().unwrap());
    }
}
