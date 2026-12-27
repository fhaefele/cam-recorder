//! The two programs of this crate, from the archive to the commands.
//!
//! The recorder does not matter here, so the installer stands in for the viewer
//! as well. Both print their name and version.

use std::{
    env, fs,
    io::Write,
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

/// A copy of the installer with something at its end.
fn with_addition(directory: &Path, addition: &str) -> PathBuf {
    let program = directory.join(Path::new(INSTALLER).file_name().unwrap());
    fs::copy(INSTALLER, &program).unwrap();
    let mut file = fs::OpenOptions::new().append(true).open(&program).unwrap();
    file.write_all(addition.as_bytes()).unwrap();
    program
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
        "cam-recorder-install",
        b"FGLIB5.dll\0",
        "uses the camera SDK",
    );
    let wide: Vec<_> = "Siso_GenICam.dll"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    refused("cam-recorder-install", &wide, "uses the camera SDK");
    refused(
        "cam-recorder-framegrabber",
        b"",
        "only built where it is used",
    );
    refused("libfglib5.so", b"", "not a program of cam-recorder");
    assert_eq!(fs::read_dir(&output).unwrap().count(), 0);
}

#[test]
fn no_path_of_the_build_computer_gets_into_an_archive() {
    let directory = tempfile::tempdir().unwrap();
    let private = directory.path().join("somebody");
    fs::create_dir(&private).unwrap();
    // On Windows, the first one can have short names and the last one the prefix
    // `\\?\`. Elsewhere it can be the target of a link.
    let paths = [
        private.join("source.rs").display().to_string(),
        format!("{}/source.rs", private.display()),
        private.canonicalize().unwrap().display().to_string(),
    ];
    for path in paths {
        let program = with_addition(directory.path(), &format!("\0{path}\0"));
        let output = Command::new(PACKAGER)
            .args(["--commit", &"a".repeat(40), "--output"])
            .arg(directory.path())
            .arg("--private")
            .arg(&private)
            .arg(program)
            .output()
            .unwrap();
        let error = error(&output);
        assert!(error.contains("contains the path"), "{error}");
    }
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
        &["install", "release.tar.gz", "--without-camera-program"][..],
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
    use std::{
        os::unix::fs::PermissionsExt,
        thread,
        time::{Duration, Instant},
    };

    use rustix::process::{Pid, Signal, kill_process};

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
    fn an_operator_installs_updates_and_uninstalls() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let archives = ["a", "b"].map(|commit| archive(directory.path(), commit));
        let command = home.join(".local/bin/cam-recorder-install");
        // At first the program from the archive, then the one that it installed.
        for (program, commit, archive) in [
            (Path::new(INSTALLER), "a", &archives[0]),
            (&command, "b", &archives[1]),
            (&command, "a", &archives[0]),
        ] {
            let done = installer(program, &home)
                .arg("install")
                .arg(archive)
                .output()
                .unwrap();
            assert!(text(&done).contains(&commit.repeat(12)), "{done:?}");
            let status = installer(&command, &home).arg("status").output().unwrap();
            let status = text(&status);
            assert!(status.contains(&commit.repeat(40)), "{status}");
            assert!(status.contains("belongs to this installation"), "{status}");
        }
        let done = installer(&command, &home)
            .arg("uninstall")
            .output()
            .unwrap();
        assert_eq!(text(&done), "active: none\n");
        assert!(!command.exists());
        assert!(!home.join(".local/share/cam-recorder-install").exists());
    }

    #[test]
    fn the_state_names_everything_that_an_operator_can_do() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let status = || {
            let output = installer(INSTALLER, &home).arg("status").output();
            let output = output.unwrap();
            assert!(output.stderr.is_empty(), "{output:?}");
            (
                output.status.success(),
                String::from_utf8(output.stdout).unwrap(),
            )
        };
        let (is_good, text) = status();
        assert!(!is_good && text.contains("looked in"), "{text}");

        let archive = archive(directory.path(), "a");
        // Another program with the name is found, because ~/.local/bin is not
        // searched.
        let other = directory.path().join("other");
        fs::create_dir(&other).unwrap();
        fs::copy(INSTALLER, other.join("cam-recorder-install")).unwrap();
        let mut install = installer(INSTALLER, &home);
        let done = install.env("PATH", &other).arg("install").arg(archive);
        let done = done.output().unwrap();
        let text = String::from_utf8(done.stdout).unwrap();
        let note = "is not in PATH, so the shell finds";
        assert!(text.contains(note), "{text}");

        fs::remove_file(home.join(".local/bin/cam-recorder-install")).unwrap();
        let (is_good, text) = status();
        assert!(!is_good && text.contains("is missing. Install"), "{text}");
        let active = home.join(".local/share/cam-recorder-install/current");
        let license = active.join("LICENSE");
        let intact = fs::read(&license).unwrap();
        fs::write(&license, "changed").unwrap();
        let (is_good, text) = status();
        let next = "Install the release again to repair it, with --camera-program";
        assert!(!is_good && text.contains(next), "{text}");
        fs::write(&license, intact).unwrap();
        let manifest = active.join("manifest.json");
        let intact = fs::read(&manifest).unwrap();
        fs::write(&manifest, "{}").unwrap();
        let (is_good, text) = status();
        assert!(!is_good && text.contains(next), "{text}");
        assert!(text.contains("commands: unknown, because"), "{text}");
        fs::write(&manifest, intact).unwrap();
        let old =
            home.join(".local/share/cam-recorder-install/versions/0.9.0-aaaaaaaaaaaa-bbbbbbbbbbbb");
        fs::create_dir(&old).unwrap();
        fs::write(old.join("cam-recorder"), "").unwrap();
        let settings = home.join(".local/share/cam-recorder-install/settings.json");
        fs::write(settings, "{").unwrap();
        let (is_good, text) = status();
        assert!(!is_good && text.contains("commands: unknown"), "{text}");
        assert!(
            text.contains("other version: ") && text.contains("Delete it"),
            "{text}"
        );
    }

    /// The container in which archives are checked has only busybox.
    #[test]
    fn the_check_of_an_archive_finds_paths_of_the_build_computer() {
        let script = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/check-archive.sh"
        );
        let directory = tempfile::tempdir().unwrap();
        let program = with_addition(directory.path(), "\0/home/somebody/source.rs\0");
        let done = package(directory.path(), "a", &[&program]);
        let archive = String::from_utf8(done.stdout).unwrap();
        let busybox = directory.path().join("busybox");
        fs::create_dir(&busybox).unwrap();
        let mut searches = vec![PathBuf::from("/usr/bin:/bin")];
        let installed = Command::new("busybox")
            .args(["--install", "-s"])
            .arg(&busybox)
            .status();
        if installed.is_ok_and(|status| status.success()) {
            searches.push(busybox);
        }
        for search in searches {
            let output = Command::new("sh")
                .arg(script)
                .args([archive.trim(); 2])
                .env("PATH", &search)
                .env("HOME", "/nowhere")
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            let error = String::from_utf8(output.stderr).unwrap();
            assert!(error.contains("contain the path /home/"), "{error}");
        }
    }

    /// The packager refuses such a program, so the archive is changed afterwards.
    #[test]
    fn the_check_of_an_archive_searches_both_for_the_camera_sdk() {
        let script = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/check-archive.sh"
        );
        let directory = tempfile::tempdir().unwrap();
        let good = archive(directory.path(), "a");
        let run = |command: &mut Command| {
            let output = command.current_dir(&directory).output().unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        run(Command::new("tar").arg("-xzf").arg(&good));
        let top = good.file_name().unwrap().to_str().unwrap();
        let top = directory.path().join(top.strip_suffix(".tar.gz").unwrap());
        let program = top.join("cam-recorder-install");
        let before = checksum_and_size(&program);
        let mut file = fs::OpenOptions::new().append(true).open(&program).unwrap();
        file.write_all(b"FGLIB5.dll\0").unwrap();
        drop(file);
        let after = checksum_and_size(&program);
        let manifest = fs::read_to_string(top.join("manifest.json")).unwrap();
        let manifest = manifest
            .replace(&before.0, &after.0)
            .replace(&before.1, &after.1);
        fs::write(top.join("manifest.json"), manifest).unwrap();
        let bad = directory.path().join("bad.tar.gz");
        let name = top.file_name().unwrap();
        run(Command::new("tar").arg("-czf").arg(&bad).arg(name));
        for archives in [[&good, &bad], [&bad, &good]] {
            let output = Command::new("sh")
                .arg(script)
                .args(archives)
                .env("HOME", "/nowhere")
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            let error = String::from_utf8(output.stderr).unwrap();
            assert!(error.contains("use the camera SDK"), "{error}");
        }
    }

    fn checksum_and_size(path: &Path) -> (String, String) {
        let output = Command::new("sha256sum").arg(path).output().unwrap();
        let checksum = text(&output)[..64].to_owned();
        (checksum, path.metadata().unwrap().len().to_string())
    }

    /// Ctrl+C reaches only the installer, and nothing can react to a kill.
    #[test]
    fn a_program_that_hangs_ends_with_the_installer() {
        for signal in [Signal::INT, Signal::KILL] {
            let directory = tempfile::tempdir().unwrap();
            let home = directory.path().join("home");
            let program = directory.path().join("cam-recorder-install");
            let started = directory.path().join("started");
            let shown = started.display();
            // The packager also asks for the version.
            let script = format!(
                "#!/bin/sh\n\
                 [ -n \"$HANGS\" ] || {{ echo 'cam-recorder-install 1.0.0'; exit; }}\n\
                 echo $$ >'{shown}.new'\n\
                 mv '{shown}.new' '{shown}'\n\
                 exec sleep 600\n"
            );
            fs::write(&program, script).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
            let done = package(directory.path(), "a", &[&program]);
            assert!(done.status.success(), "{done:?}");
            let archive = String::from_utf8(done.stdout).unwrap();
            let mut child = installer(INSTALLER, &home)
                .env("PATH", "/usr/bin:/bin")
                .env("HANGS", "yes")
                .args(["install", archive.trim()])
                .spawn()
                .unwrap();
            let wait_until = |is_true: &dyn Fn() -> bool| {
                let end = Instant::now() + Duration::from_secs(20);
                while !is_true() {
                    assert!(Instant::now() < end, "{signal:?}: this takes too long");
                    thread::sleep(Duration::from_millis(5));
                }
            };
            wait_until(&|| started.exists());
            let process = fs::read_to_string(&started).unwrap();
            let program = Path::new("/proc").join(process.trim()).join("exe");
            assert!(fs::read_link(&program).is_ok());
            kill_process(Pid::from_child(&child), signal).unwrap();
            child.wait().unwrap();
            wait_until(&|| fs::read_link(&program).is_err());
        }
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
        assert!(
            error.ends_with("No working program or command was changed\n"),
            "{error}"
        );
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

/// The script that tries an archive must not overlook a problem. Its function gets
/// an installer here that prints the right commit.
#[cfg(target_os = "linux")]
#[test]
fn the_check_of_an_archive_fails_with_the_programs() {
    let script = include_str!("../../../scripts/check-archive.sh");
    let start = script.find("\nexpect() {").unwrap();
    let end = start + script[start..].find("\n}\n").unwrap() + 3;
    let release = tempfile::tempdir().unwrap();
    fs::write(release.path().join("cam-recorder-viewer"), "").unwrap();
    let is_accepted = |status: i32, version: i32, commit: &str| {
        let text = format!(
            "set -eu\nfail() {{ echo \"error: $1\"; exit 1; }}\n\
             commit_of() {{ echo '{commit}'; }}\n\
             show() {{ printf 'active: example\\n  commit abc, no camera program\\n'; return {status}; }}\n\
             cam-recorder-viewer() {{ echo 'cam-recorder-viewer 1.0.0'; return {version}; }}\n\
             installer=show release=$1\n{}\nexpect archive\n",
            &script[start..end]
        );
        // Not every sh accepts the name of the viewer for a function.
        let mut check = Command::new("bash");
        check.args(["-c", &text, "bash"]).arg(release.path());
        check.output().unwrap().status.success()
    };
    assert!(is_accepted(0, 0, "abc"));
    assert!(!is_accepted(1, 0, "abc"), "status failed");
    assert!(!is_accepted(0, 1, "abc"), "a program failed");
    assert!(!is_accepted(0, 0, "abd"), "another commit");
    assert!(!is_accepted(0, 0, ""), "no commit");
}
