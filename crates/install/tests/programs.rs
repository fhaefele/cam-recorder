//! The two programs of this crate, from the archive to the commands.
//!
//! The recorder does not matter here, so the installer stands in for the viewer
//! as well. Both print their name and version.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::OnceLock,
};

#[path = "support/write.rs"]
mod write;

use write::write_program;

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

/// The installer as a release has it, without what only a debugger needs. Packing
/// that would take most of the time of these tests.
fn small_installer() -> &'static [u8] {
    static PROGRAM: OnceLock<Vec<u8>> = OnceLock::new();
    PROGRAM.get_or_init(|| {
        let directory = tempfile::tempdir().unwrap();
        let small = directory.path().join("small");
        let mut strip = Command::new("strip");
        let is_done = cfg!(target_os = "linux")
            && strip
                .arg("-o")
                .args([small.as_os_str(), INSTALLER.as_ref()])
                .status()
                .is_ok_and(|status| status.success());
        fs::read(if is_done {
            &small
        } else {
            Path::new(INSTALLER)
        })
        .unwrap()
    })
}

/// The installer as if it was built from another commit. In a build for tests, it
/// contains 40 zeros in the place of the commit.
fn installer_from(directory: &Path, commit: &str) -> PathBuf {
    let mut content = small_installer().to_vec();
    let mut zeros = 0;
    for at in 0..content.len() {
        zeros = if content[at] == b'0' { zeros + 1 } else { 0 };
        if zeros == 40 {
            content[at - 39..=at].copy_from_slice(commit.repeat(40).as_bytes());
            zeros = 0;
        }
    }
    let program = directory
        .join(format!("built-from-{commit}"))
        .join(Path::new(INSTALLER).file_name().unwrap());
    fs::create_dir_all(program.parent().unwrap()).unwrap();
    write_program(&program, content);
    program
}

/// The path of a new archive with the installer.
fn archive(output: &Path, commit: &str) -> PathBuf {
    let done = package(output, commit, &[&installer_from(output, commit)]);
    assert!(done.status.success(), "{done:?}");
    PathBuf::from(String::from_utf8(done.stdout).unwrap().trim())
}

#[test]
fn programs_of_another_commit_are_not_packed() {
    let directory = tempfile::tempdir().unwrap();
    let error = error(&package(directory.path(), "a", &[Path::new(INSTALLER)]));
    let expected = format!("was built from commit {} and not from", "0".repeat(40));
    assert!(error.contains(&expected), "{error}");
}

/// A copy of the installer with something at its end.
fn with_addition(directory: &Path, addition: &str) -> PathBuf {
    let program = installer_from(directory, "0");
    let mut content = fs::read(&program).unwrap();
    content.extend(addition.as_bytes());
    write_program(&program, content);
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
        .map(|directory| fs::read(archive(directory.path(), "0")).unwrap());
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
        write_program(&program, content);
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
    let version = concat!("cam-recorder-install ", env!("CARGO_PKG_VERSION"));
    let expected = format!("{version}\ncommit {}\n", "0".repeat(40));
    assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
}

#[cfg(not(target_os = "linux"))]
#[test]
fn installing_is_refused_with_a_way_out() {
    for arguments in [
        &["install", "release.tar.gz", "--no-cameras"][..],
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
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        sync::{Arc, Mutex},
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

    const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../install.sh");
    const FILE: &str = "cam-recorder-linux-x86_64.tar.gz";
    const VERSION: &str = env!("CARGO_PKG_VERSION");

    /// A computer on which nothing is installed yet, with a directory in the place
    /// of GitHub.
    struct NewComputer {
        directory: tempfile::TempDir,
        /// How any commit relates to any other one, for the installer.
        order: Arc<Mutex<&'static str>>,
        api: String,
    }

    /// Answers every question how two commits relate to each other.
    fn compare(listener: &TcpListener, order: &Mutex<&'static str>) {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            let question = lines.next().unwrap().unwrap();
            while lines.next().is_some_and(|line| !line.unwrap().is_empty()) {}
            assert!(question.contains("/compare/"), "{question}");
            let answer = format!("{{\"status\": \"{}\"}}", order.lock().unwrap());
            let length = answer.len();
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n");
            write!(stream, "{head}Connection: close\r\n\r\n{answer}").unwrap();
        }
    }

    impl NewComputer {
        fn offline() -> Self {
            let directory = tempfile::tempdir().unwrap();
            fs::create_dir(directory.path().join("home")).unwrap();
            Self {
                directory,
                order: Arc::new(Mutex::new("ahead")),
                api: "http://127.0.0.1:9".to_owned(),
            }
        }

        fn new() -> Self {
            let mut computer = Self::offline();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            computer.api = format!("http://{}", listener.local_addr().unwrap());
            let order = computer.order.clone();
            thread::spawn(move || compare(&listener, &order));
            computer
        }

        fn path(&self, path: &str) -> PathBuf {
            self.directory.path().join(path)
        }

        fn publish(&self, place: &str, commit: &str) {
            let place = self.path("fhaefele/cam-recorder/releases").join(place);
            fs::create_dir_all(&place).unwrap();
            fs::copy(archive(self.directory.path(), commit), place.join(FILE)).unwrap();
            fs::write(
                place.join(format!("{FILE}.sha256")),
                checksum(&place.join(FILE)),
            )
            .unwrap();
        }

        /// Lets `gh` have a build of the main branch.
        fn build(&self, commit: &str) {
            let build = archive(self.directory.path(), commit);
            let script = format!(
                "#!/bin/sh\ncase $* in\n'auth token'*) echo secret ;;\n*/runs\\?*head_sha*) echo 7 {} ;;\n*/runs\\?*) echo 7 ;;\n\
                 */runs/7/artifacts*) echo '8 sha256:{}' ;;\n*) exit 1 ;;\nesac\n",
                commit.repeat(40),
                &checksum(&build)[..64],
            );
            self.gh(&script);
            // GitHub itself is never asked. It gives the file to users that it knows.
            let script = format!(
                "#!/bin/sh\ncase $* in\n\
                 *https://api.github.com/repos/fhaefele/cam-recorder/actions/artifacts/8/zip*)\n\
                 [ \"$(cat)\" = 'Authorization: Bearer secret' ] || exit 22\n\
                 while [ \"$1\" != -o ]; do shift; done\ncp '{}' \"$2\" ;;\n\
                 *https://*) exit 6 ;;\n*) exec /usr/bin/curl \"$@\" ;;\nesac\n",
                build.display()
            );
            write_program(&self.path("tools/curl"), script);
        }

        fn gh(&self, script: &str) {
            let gh = self.path("tools/gh");
            fs::create_dir_all(gh.parent().unwrap()).unwrap();
            write_program(&gh, script);
        }

        /// Runs the script from its standard input, as after a download.
        fn run(&self, shell: &str, arguments: &[&str]) -> Output {
            self.run_script(shell, fs::File::open(SCRIPT).unwrap(), arguments)
        }

        fn run_script(&self, shell: &str, script: fs::File, arguments: &[&str]) -> Output {
            let place = format!("file://{}", self.directory.path().display());
            self.run_from(&place, shell, script, arguments)
        }

        fn run_from(
            &self,
            github: &str,
            shell: &str,
            script: fs::File,
            arguments: &[&str],
        ) -> Output {
            let tools = format!("{}:/usr/bin:/bin", self.path("tools").display());
            // A script that waits for ever fails.
            Command::new("/usr/bin/timeout")
                .args(["100", shell, "-s", "--", "--non-interactive"])
                .args(arguments)
                .stdin(script)
                .env_clear()
                .env("HOME", self.path("home"))
                .env("TMPDIR", self.directory.path().join("home"))
                .env("PATH", tools)
                .env("CAM_RECORDER_GITHUB_API", &self.api)
                .env("CAM_RECORDER_GITHUB", github)
                .output()
                .unwrap()
        }

        fn settings(&self) -> String {
            let settings = ".local/share/cam-recorder-install/settings.json";
            fs::read_to_string(self.path("home").join(settings)).unwrap()
        }

        fn names_in_home(&self) -> Vec<String> {
            let entries = fs::read_dir(self.path("home")).unwrap();
            let name = |entry: std::io::Result<fs::DirEntry>| {
                entry.unwrap().file_name().into_string().unwrap()
            };
            entries.map(name).collect()
        }
    }

    fn checksum(path: &Path) -> String {
        text(&Command::new("sha256sum").arg(path).output().unwrap())
    }

    #[test]
    fn the_script_refuses_a_link_in_place_of_the_installer() {
        let computer = NewComputer::offline();
        let place = computer.path("fhaefele/cam-recorder/releases/latest/download");
        fs::create_dir_all(&place).unwrap();
        let archive = place.join(FILE);
        let release = computer.path("release");
        fs::create_dir(&release).unwrap();
        std::os::unix::fs::symlink(
            computer.path("another"),
            release.join("cam-recorder-install"),
        )
        .unwrap();
        let done = Command::new("tar")
            .current_dir(&computer.directory)
            .arg("-czf")
            .arg(&archive)
            .arg("release")
            .output()
            .unwrap();
        assert!(done.status.success());
        fs::write(place.join(format!("{FILE}.sha256")), checksum(&archive)).unwrap();
        let refused = error(&computer.run("sh", &[]));
        assert!(refused.contains("no installer"), "{refused}");
    }

    #[test]
    fn the_script_checks_the_commit_of_the_main_build() {
        let computer = NewComputer::offline();
        computer.build("a");
        let gh = fs::read_to_string(computer.path("tools/gh")).unwrap();
        computer.gh(&gh.replace(&"a".repeat(40), &"b".repeat(40)));
        let refused = error(&computer.run("sh", &["--channel", "main"]));
        assert!(
            refused.contains("commit") && refused.contains(&"b".repeat(12)),
            "{refused}"
        );
        assert!(computer.names_in_home().is_empty());
    }

    #[test]
    fn an_unreachable_release_on_stable_does_not_call_for_gh() {
        let computer = NewComputer::offline();
        computer.publish("latest/download", "a");
        text(&computer.run("sh", &[]));
        let before = computer.settings();
        fs::rename(computer.path("fhaefele"), computer.path("unavailable")).unwrap();
        computer.gh("#!/bin/sh\nexit 1\n");
        let refused = error(&computer.run("sh", &[]));
        assert!(refused.contains("cannot be reached"), "{refused}");
        assert!(!refused.contains("gh "), "{refused}");
        assert_eq!(computer.settings(), before);
    }

    #[test]
    fn the_script_lets_the_installer_read_the_channel() {
        let computer = NewComputer::offline();
        computer.publish("latest/download", "a");
        computer.build("b");
        text(&computer.run("sh", &["--channel", "main"]));
        let settings = computer.path("home/.local/share/cam-recorder-install/settings.json");
        let compact: serde_json::Value = serde_json::from_str(&computer.settings()).unwrap();
        fs::write(&settings, compact.to_string()).unwrap();
        let again = text(&computer.run("sh", &[]));
        assert!(
            again.contains("already installed") && again.contains(&"b".repeat(12)),
            "{again}"
        );
        fs::rename(computer.path("fhaefele"), computer.path("unavailable")).unwrap();
        let again = text(&computer.run("sh", &[]));
        assert!(
            again.contains("already installed") && again.contains(&"b".repeat(12)),
            "{again}"
        );
        fs::rename(computer.path("unavailable"), computer.path("fhaefele")).unwrap();
        fs::remove_file(&settings).unwrap();
        assert!(
            Command::new("mkfifo")
                .arg(&settings)
                .status()
                .unwrap()
                .success()
        );
        let refused = error(&computer.run("sh", &[]));
        assert!(refused.contains("not a regular file"), "{refused}");
    }

    #[test]
    fn one_command_installs_on_a_new_computer() {
        for shell in ["sh", "bash"] {
            let computer = NewComputer::new();
            computer.publish("latest/download", "a");
            computer.publish(&format!("download/v{VERSION}"), "b");
            computer.build("c");
            for (arguments, commit, channel) in [
                (&["--completion", "bash"][..], "a", "stable"),
                (&["--version", VERSION], "b", "stable"),
                (
                    &[&format!("--version=v{VERSION}"), "--channel=stable"],
                    "b",
                    "stable",
                ),
                (&["--channel", "main"], "c", "main"),
            ] {
                let done = computer.run(shell, arguments);
                assert!(text(&done).contains(&commit.repeat(12)), "{done:?}");
                let expected = format!("\"channel\": \"{channel}\"");
                assert!(computer.settings().contains(&expected));
            }
            let mut left = computer.names_in_home();
            left.sort();
            assert_eq!(left, [".bashrc", ".local"]);
        }
    }

    /// Somebody who follows the main branch runs the documented command again.
    #[test]
    fn the_same_command_again_keeps_the_channel_and_a_newer_version() {
        let computer = NewComputer::new();
        computer.publish("latest/download", "a");
        computer.publish(&format!("download/v{VERSION}"), "d");
        computer.build("b");
        let says = |arguments: &[&str], commit: &str, note: &str| {
            let done = text(&computer.run("sh", arguments));
            let active = done.lines().next().unwrap();
            assert!(active.contains(&commit.repeat(12)), "{done}");
            assert!(done.contains(note), "{done}");
        };
        let main = "\"channel\": \"main\"";
        says(&["--channel", "main"], "b", "");
        let before = computer.settings();
        says(&[], "b", "is already installed");
        assert!(before.contains(main) && computer.settings() == before);
        // Newer or older than the installed one, as GitHub says.
        computer.build("c");
        *computer.order.lock().unwrap() = "behind";
        says(&[], "b", "older than the installed version");
        *computer.order.lock().unwrap() = "ahead";
        says(&[], "c", "");
        assert!(computer.settings().contains(main));

        *computer.order.lock().unwrap() = "behind";
        says(
            &["--channel", "stable"],
            "c",
            "older than the installed version",
        );
        assert!(!computer.settings().contains(main));
        says(&["--version", VERSION], "d", "");
        // Also if only the settings are left.
        says(
            &["--channel", "main"],
            "d",
            "older than the installed version",
        );
        let root = computer.path("home/.local/share/cam-recorder-install");
        fs::remove_dir_all(root.join("versions")).unwrap();
        fs::remove_file(root.join("current")).unwrap();
        says(&[], "c", "");
        assert!(computer.settings().contains(main));
    }

    /// The file and its checksum fit together, but they are those of another release.
    #[test]
    fn the_script_installs_no_other_release_than_the_named_one() {
        let computer = NewComputer::new();
        computer.publish("download/v0.9.0", "b");
        let refused = || {
            let error = error(&computer.run("sh", &["--version", "0.9.0"]));
            let expected = format!("the files are version {VERSION} and not 0.9.0");
            assert!(error.contains(&expected), "{error}");
        };
        refused();
        assert!(computer.names_in_home().is_empty());
        computer.publish("latest/download", "a");
        text(&computer.run("sh", &[]));
        let before = computer.settings();
        refused();
        let command = computer.path("home/.local/bin/cam-recorder-install");
        let version = Command::new(command).arg("--version").output().unwrap();
        assert!(text(&version).contains(&"a".repeat(40)));
        assert_eq!(computer.settings(), before);
    }

    /// As after a download that broke off.
    #[test]
    fn a_part_of_the_script_does_nothing() {
        let computer = NewComputer::new();
        let script = fs::read(SCRIPT).unwrap();
        let part = computer.path("part");
        let last = script.trim_ascii_end().len();
        for end in last - 60..last {
            fs::write(&part, &script[..end]).unwrap();
            // Whoever gets that far says that this channel does not exist.
            for arguments in [&["--channel", "beta"][..], &[]] {
                let done = computer.run_script("sh", fs::File::open(&part).unwrap(), arguments);
                let errors = String::from_utf8(done.stderr).unwrap();
                assert!(!errors.contains("install.sh: error"), "{end}: {errors}");
            }
        }
        fs::write(&part, &script[..last]).unwrap();
        let done =
            computer.run_script("sh", fs::File::open(&part).unwrap(), &["--channel", "beta"]);
        assert!(error(&done).contains("beta does not exist"));
    }

    #[test]
    fn the_script_changes_nothing_if_something_is_wrong() {
        let computer = NewComputer::new();
        let refused = |arguments: &[&str], problem: &str| {
            let error = error(&computer.run("sh", arguments));
            assert!(error.contains(problem), "{error}");
            assert!(computer.names_in_home().is_empty(), "{problem}");
        };
        refused(&[], "there is no such release");
        refused(&["--channel", "beta"], "beta does not exist");
        refused(&["--channel"], "needs a value");
        for empty in [
            &["--version", ""][..],
            &["--version="],
            &["--channel", ""],
            &["--channel="],
        ] {
            refused(empty, "needs a value");
        }
        refused(
            &["--channel", "main", "--version", "1.0.0"],
            "names a release",
        );
        computer.gh("#!/bin/sh\nexit 1\n");
        refused(&["--channel", "main"], "gh auth login");
        computer.gh("#!/bin/sh\n[ \"$1\" = auth ]\n");
        refused(&["--channel", "main"], "GitHub cannot be asked");
        // As before the checks have stored any file.
        computer.gh("#!/bin/sh\ncase $* in *artifacts*) ;; *) echo 7 ;; esac\n");
        refused(&["--channel", "main"], "nothing to install at the moment");
        computer.publish("latest/download", "a");
        let file = "fhaefele/cam-recorder/releases/latest/download/";
        fs::write(computer.path(file).join(FILE), "damaged").unwrap();
        refused(&[], "right checksum");
    }

    /// The script waits a minute. Here, each of its minutes takes a second.
    #[test]
    fn the_script_does_not_wait_for_ever() {
        let computer = NewComputer::new();
        // It gets connections, but nobody answers.
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", silent.local_addr().unwrap());
        computer.gh("#!/bin/sh\n[ \"$1\" = auth ] || exec sleep 1000\n");
        for tool in ["curl", "timeout"] {
            let script = format!(
                "#!/bin/sh\nfor word do\nshift\n[ \"$word\" != 60 ] || word=1\n\
                 set -- \"$@\" \"$word\"\ndone\nexec /usr/bin/{tool} \"$@\"\n"
            );
            write_program(&computer.path("tools").join(tool), script);
        }
        for (channel, problem) in [
            ("stable", "it cannot be reached"),
            ("main", "GitHub cannot be asked"),
        ] {
            let script = fs::File::open(SCRIPT).unwrap();
            let done = computer.run_from(&address, "sh", script, &["--channel", channel]);
            let error = error(&done);
            assert!(error.contains(problem), "{error}");
            assert!(computer.names_in_home().is_empty());
        }
    }

    #[test]
    fn maintenance_refuses_another_installation() {
        let directory = tempfile::tempdir().unwrap();
        let archive = archive(directory.path(), "a");
        let homes = ["one", "two"].map(|name| directory.path().join(name));
        let command = ".local/bin/cam-recorder-install";
        for home in &homes {
            text(
                &installer(INSTALLER, home)
                    .args(["install", "--non-interactive"])
                    .arg(&archive)
                    .output()
                    .unwrap(),
            );
        }
        for args in [&["repair"][..], &["update"], &["uninstall", "--yes"]] {
            let refused = installer(homes[0].join(command), &homes[1])
                .args(args)
                .output()
                .unwrap();
            let message = error(&refused);
            assert!(
                message.contains("XDG_DATA_HOME")
                    && message.contains("one/")
                    && message.contains("two/"),
                "{message}"
            );
        }
        assert!(homes.iter().all(|home| home.join(command).is_file()));
    }

    #[test]
    fn maintenance_names_its_own_program_when_another_is_first() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home with space");
        let archive = archive(directory.path(), "a");
        text(
            &installer(INSTALLER, &home)
                .args(["install", "--non-interactive"])
                .arg(archive)
                .output()
                .unwrap(),
        );
        let name = "cam-recorder-install";
        let program = home.join(".local/bin").join(name);
        let other = directory.path().join(name);
        write_program(&other, "#!/bin/sh\nexit 9\n");
        fs::remove_file(home.join(".local/share/cam-recorder-install/current/LICENSE")).unwrap();
        let output = installer(&program, &home)
            .env("PATH", directory.path())
            .arg("status")
            .output()
            .unwrap();
        let report = String::from_utf8(output.stdout).unwrap();
        let path = program.canonicalize().unwrap();
        assert!(
            report.contains(&format!("'{}' repair", path.display())),
            "{report}"
        );
    }

    #[test]
    fn removing_needs_consent_and_previews_change_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let archive = archive(directory.path(), "a");
        let run = |arguments: &[&str]| {
            // The installed one as soon as it exists, as an operator does.
            let installed = home.join(".local/bin/cam-recorder-install");
            let program = if installed.exists() {
                &installed
            } else {
                Path::new(INSTALLER)
            };
            installer(program, &home).args(arguments).output().unwrap()
        };
        let archive = archive.to_str().unwrap();
        let plan = text(&run(&["install", archive, "--dry-run"]));
        assert!(plan.starts_with("would install version"), "{plan}");
        assert!(!home.exists());
        text(&run(&["install", archive, "--non-interactive"]));
        let refused = error(&run(&["uninstall", "--non-interactive"]));
        assert!(refused.contains("Pass --yes"), "{refused}");
        let plan = text(&run(&["uninstall", "--dry-run"]));
        assert!(plan.contains("would remove"), "{plan}");
        let refused = error(&run(&["update", "--check"]));
        assert!(refused.contains("--channel"), "{refused}");
        assert!(home.join(".local/bin/cam-recorder-install").exists());
        text(&run(&["uninstall", "--yes"]));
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
                .args(["install", "--non-interactive"])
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
            .args(["uninstall", "--yes"])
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
        assert!(!is_good && text.contains("is missing. Restore"), "{text}");
        let active = home.join(".local/share/cam-recorder-install/current");
        let license = active.join("LICENSE");
        let intact = fs::read(&license).unwrap();
        fs::write(&license, "changed").unwrap();
        let (is_good, text) = status();
        let next = &format!(
            "Restore it with `'{}' repair`",
            Path::new(INSTALLER).canonicalize().unwrap().display()
        );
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
        assert!(
            !is_good && text.contains("commands, channel, cameras and shells: unknown"),
            "{text}"
        );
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
        let done = package(directory.path(), "0", &[&program]);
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

    #[test]
    fn an_archive_has_the_licences_of_everything_in_it() {
        let directory = tempfile::tempdir().unwrap();
        let archive = archive(directory.path(), "a");
        let read = |name: &str| {
            let mut tar = Command::new("tar");
            tar.args(["-xzOf"]).arg(&archive).arg("--wildcards");
            text(&tar.arg(format!("*/{name}")).output().unwrap())
        };
        let packages = read("LICENSE-DEPENDENCIES");
        for name in ["clap ", "serde_json ", "zlib-rs ", "LLVM-exception, which"] {
            assert!(packages.contains(&format!("\n{name}")), "{name}");
        }
        // Only the tests need it.
        assert!(!packages.contains("\nproptest "));
        assert!(read("LICENSE-RUST-LIBRARY.html").contains("Rust Standard Library"));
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
                 [ -n \"$HANGS\" ] || {{ echo 'cam-recorder-install 1.0.0'; \
                 echo 'commit {}'; exit; }}\n\
                 echo $$ >'{shown}.new'\n\
                 mv '{shown}.new' '{shown}'\n\
                 exec sleep 600\n",
                "a".repeat(40)
            );
            write_program(&program, script);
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
    let commands = release.path().join(".local/bin");
    fs::create_dir_all(&commands).unwrap();
    let is_accepted = |status: i32, version: i32, commit: &str| {
        let viewer = commands.join("cam-recorder-viewer");
        write_program(
            &viewer,
            format!("#!/bin/sh\necho 'cam-recorder-viewer 1.0.0'\nexit {version}\n"),
        );
        let text = format!(
            "set -eu\nfail() {{ echo \"error: $1\"; exit 1; }}\n\
             commit_of() {{ echo '{commit}'; }}\n\
             show() {{ printf 'active: example\\n  commit abc, no camera program\\n'; return {status}; }}\n\
             cam-recorder-viewer() {{ echo 'cam-recorder-viewer 1.0.0'; }}\n\
             installer=show release=$1\n{}\nexpect archive\n",
            &script[start..end]
        );
        // Not every sh accepts the name of the viewer for a function.
        let mut check = Command::new("bash");
        check
            .env("HOME", release.path())
            .args(["-c", &text, "bash"])
            .arg(release.path());
        check.output().unwrap().status.success()
    };
    assert!(is_accepted(0, 0, "abc"));
    assert!(!is_accepted(1, 0, "abc"), "status failed");
    assert!(!is_accepted(0, 1, "abc"), "a program failed");
    assert!(!is_accepted(0, 0, "abd"), "another commit");
    assert!(!is_accepted(0, 0, ""), "no commit");
}
