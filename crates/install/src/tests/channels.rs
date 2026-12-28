//! Builds from the channels, with a local server in the place of GitHub.

use std::{
    env,
    net::TcpListener,
    time::{Duration, Instant},
};

use serde_json::json;

use super::{server::Server, *};

/// Computers that ask a server, with builds that it knows.
pub(super) struct Online {
    pub scene: Scene,
    pub server: Server,
    files: Mutex<Vec<serde_json::Value>>,
}

pub(super) fn from(channel: Channel) -> Options {
    Options {
        channel: Some(channel),
        ..Options::default()
    }
}

fn asset() -> String {
    let (system, architecture) = (env::consts::OS, env::consts::ARCH);
    format!("cam-recorder-{system}-{architecture}.tar.gz")
}

impl Online {
    pub fn new() -> Self {
        let online = Self {
            scene: Scene::new(),
            server: Server::start(),
            files: Mutex::default(),
        };
        // It gives what the test has put there, like gh to a user it knows.
        online.scene.tool(
            "gh",
            &format!(
                "#!/bin/sh\n[ \"$1\" = api ] || exit 1\nid=${{2%/zip}}\n\
                 exec cat '{}/artifact-'\"${{id##*/}}\"\n",
                online.scene.home.path().display()
            ),
        );
        online
    }

    pub fn computer(&self) -> Computer {
        Computer {
            api: self.server.address.clone(),
            ..Scene::computer(self.scene.home.path())
        }
    }

    pub fn installation(&self) -> Installation {
        Scene::with_computer(self.computer(), Arc::new(|_, _| Ok(())))
    }

    pub fn archive(&self, version: &str) -> Vec<u8> {
        let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        let release = self.scene.release(version);
        for name in [MANIFEST, "cam-recorder", "cam-recorder-viewer"] {
            archive
                .append_path_with_name(release.join(name), format!("top/{name}"))
                .unwrap();
        }
        archive.into_inner().unwrap().finish().unwrap()
    }

    /// Publishes a release, which is not the newest one yet.
    pub fn publish(&self, version: &str) -> serde_json::Value {
        let archive = self.archive(version);
        let release = json!({
            "tag_name": format!("v{version}"),
            "assets": [{
                "name": asset(),
                "size": archive.len(),
                "digest": format!("sha256:{}", sha256(&archive)),
                "browser_download_url":
                    format!("{}{}/files/{version}", self.server.address, server::REPOSITORY),
            }],
        });
        let tag = format!("releases/tags/v{version}");
        self.server.set(&tag, 200, release.to_string());
        self.server
            .set(&format!("commits/v{version}"), 200, commit(version));
        self.server.set(&format!("files/{version}"), 200, archive);
        release
    }

    pub fn publish_newest(&self, version: &str) {
        let release = self.publish(version);
        self.server.set("releases/latest", 200, release.to_string());
    }

    /// Lets the main branch have these builds, the newest one first.
    pub fn build(&self, versions: &[&str]) {
        let mut runs = Vec::new();
        for (index, version) in versions.iter().enumerate() {
            let id = version.replace('.', "").parse::<u64>().unwrap();
            let run = json!({
                "id": id,
                "head_sha": commit(version),
                "head_branch": "main",
                "event": "push",
                "conclusion": "success",
            });
            let archive = self.archive(version);
            self.set_artifact(id, &archive, false);
            fs::write(self.scene.path(&format!("artifact-{id}")), archive).unwrap();
            let only = json!({"workflow_runs": [run]}).to_string();
            let name = commit(version);
            self.server
                .set(&format!("actions/workflows/ci.yml/runs?{name}"), 200, only);
            self.server
                .set(&format!("commits/{}", &name[..12]), 200, name.clone());
            for older in &versions[index + 1..] {
                self.set_order(older, version, "ahead");
                self.set_order(version, older, "behind");
            }
            runs.push(run);
        }
        let runs = json!({"workflow_runs": runs}).to_string();
        self.server.set("actions/workflows/ci.yml/runs", 200, runs);
    }

    /// Stores a file for a run, in the list of the run and in that of all runs.
    fn set_artifact(&self, id: u64, archive: &[u8], expired: bool) {
        let mut files = self.files.lock().unwrap();
        files.retain(|file| file["id"] != id);
        files.push(json!({
            "id": id, "name": asset(), "size_in_bytes": archive.len(), "expired": expired,
            "digest": format!("sha256:{}", sha256(archive)), "workflow_run": {"id": id},
        }));
        let other = json!({
            "id": 1, "name": "cam-recorder-other-computer.tar.gz", "size_in_bytes": 1,
            "expired": false, "digest": "sha256:0", "workflow_run": {"id": id},
        });
        let own = json!({"artifacts": [other, files.last()]}).to_string();
        let path = format!("actions/runs/{id}/artifacts");
        self.server.set(&path, 200, own);
        let mut all = files.clone();
        all.insert(0, other);
        let all = json!({"artifacts": all}).to_string();
        self.server.set("actions/artifacts", 200, all);
    }

    pub fn set_order(&self, old: &str, new: &str, status: &str) {
        let path = format!("compare/{}...{}", &commit(old)[..12], commit(new));
        let answer = json!({"status": status}).to_string();
        self.server.set(&path, 200, answer);
    }
}

fn update(online: &Online) -> Result<Change, Error> {
    online.installation().update(None, &Options::default())
}

fn assert_says(result: Result<Change, Error>, problem: &str) {
    let error = result.expect_err(problem);
    assert!(error.to_string().contains(problem), "{error}");
}

/// The checks and a release store the file under the name that is asked for.
#[test]
#[cfg(target_arch = "x86_64")]
fn the_workflows_name_the_file_that_the_installer_wants() {
    let workflow = include_str!("../../../../.github/workflows/archive.yml");
    let expected = format!("file: {}\n", asset());
    assert!(workflow.contains(&expected), "{expected}");
}

#[test]
fn releases_are_followed() {
    let online = Online::new();
    let installation = online.installation();
    let stable = from(Channel::Stable);
    let result = installation.install_from_channel(None, &stable);
    assert_says(result, "no release was published yet");
    assert!(!online.scene.root().exists());

    online.publish_newest(OLD);
    installation.install_from_channel(None, &stable).unwrap();
    online.scene.assert_runs(OLD);
    let current = installation.find_update(None, &Options::default()).unwrap();
    assert!(matches!(&current, Update::None(why) if why.contains("already installed")));
    online.server.asked();
    update(&online).unwrap();
    // Nothing was loaded for that.
    let asked = online.server.asked();
    assert!(
        !asked.iter().any(|path| path.contains("/files/")),
        "{asked:?}"
    );

    online.publish_newest(NEW);
    let found = installation.find_update(None, &Options::default()).unwrap();
    assert!(matches!(&found, Update::Available(name) if name.contains(NEW)));
    online.scene.assert_runs(OLD);
    update(&online).unwrap();
    online.scene.assert_runs(NEW);
    // Loaded files do not stay.
    let left = ["current", "lock", "settings.json", "versions"];
    assert_eq!(names(&online.scene.root()), left);
}

#[test]
fn an_earlier_release_is_installed_only_by_its_name() {
    let online = Online::new();
    let installation = online.installation();
    online.publish_newest(NEW);
    let stable = from(Channel::Stable);
    installation.install_from_channel(None, &stable).unwrap();
    // As after a release that was withdrawn. 1.9 is older than 1.10.
    online.publish_newest("1.10.0");
    update(&online).unwrap();
    online.publish_newest("1.9.0");
    let change = update(&online).unwrap();
    assert!(change.notes[0].contains("older than the installed"));
    online.scene.assert_runs("1.10.0");

    for name in ["1.9.0", "v1.10.0"] {
        let version = Some(name.to_owned());
        installation.update(version, &Options::default()).unwrap();
        online.scene.assert_runs(name.trim_start_matches('v'));
    }
    let version = || Some("7.0.0".to_owned());
    let result = installation.update(version(), &Options::default());
    assert_says(result, "there is no release 7.0.0");
    let result = installation.update(version(), &from(Channel::Main));
    assert_says(result, "cannot come from the channel main");
    online.scene.assert_runs("1.10.0");
}

#[test]
fn another_release_than_the_named_one_is_refused() {
    let online = Online::new();
    online.publish_newest(OLD);
    let options = from(Channel::Stable);
    let install = |version: &str| {
        let version = Some(version.to_owned());
        online
            .installation()
            .install_from_channel(version, &options)
    };
    let wrong = online.publish(OLD).to_string();
    let tag = format!("releases/tags/v{NEW}");
    online.server.set(&tag, 200, wrong);
    assert_says(install(NEW), "instead of");
    assert!(!online.scene.root().exists());
    install(OLD).unwrap();
    assert_says(install(NEW), "instead of");
    online.scene.assert_runs(OLD);
}

/// Without the options, the command would install something else than what was found.
#[test]
fn a_check_names_the_command_for_what_it_found() {
    #[derive(clap::Parser)]
    struct Program {
        #[command(flatten)]
        arguments: UpdateArguments,
    }
    let online = Online::new();
    online.publish(OLD);
    online.publish_newest(NEW);
    online.build(&["1.2.0"]);
    online.set_order(NEW, "1.2.0", "ahead");
    let installation = online.installation();
    let stable = from(Channel::Stable);
    installation.install_from_channel(None, &stable).unwrap();
    for options in [
        &["--version", OLD][..],
        &["--channel", "stable", "--version", OLD, "--no-cameras"],
        &["--channel", "main"],
        &["--channel", "main", "--cameras"],
        // The installed version has no camera program.
        &["--cameras"],
    ] {
        let words = ["update", "--check"].iter().chain(options);
        let arguments = <Program as clap::Parser>::parse_from(words).arguments;
        let (text, _) =
            maintenance::update(&installation, &arguments, "cam-recorder self").unwrap();
        let expected = format!("`cam-recorder self update {}`", options.join(" "));
        assert!(text.contains(&expected), "{expected}: {text}");
    }
}

#[test]
fn the_main_branch_is_followed_only_forwards() {
    let online = Online::new();
    let installation = online.installation();
    let main = from(Channel::Main);
    let result = installation.install_from_channel(None, &main);
    assert_says(result, "stores no build of the main branch");
    online.build(&[NEW, OLD]);
    installation.install_from_channel(None, &main).unwrap();
    online.scene.assert_runs(NEW);
    // A release changes nothing for somebody on the main branch.
    online.publish_newest("5.0.0");
    let change = update(&online).unwrap();
    assert!(change.notes[0].contains("already installed"), "{change:?}");

    online.build(&["1.2.0", NEW, OLD]);
    update(&online).unwrap();
    online.scene.assert_runs("1.2.0");
    online.set_order("1.2.0", OLD, "behind");
    online.build(&[OLD]);
    let change = update(&online).unwrap();
    assert!(change.notes[0].contains("older than the installed"));

    online.build(&["2.0.0"]);
    online.set_order("1.2.0", "2.0.0", "diverged");
    assert_says(update(&online), "Uninstall first");
    online.set_order("1.2.0", "2.0.0", "unknown");
    assert_says(update(&online), "cannot compare");
    online.scene.assert_runs("1.2.0");
}

#[test]
fn a_build_that_is_no_longer_stored_is_passed_over() {
    let online = Online::new();
    let installation = online.installation();
    online.build(&[NEW, OLD]);
    let id = 110;
    online.set_artifact(id, b"", true);
    let main = from(Channel::Main);
    installation.install_from_channel(None, &main).unwrap();
    online.scene.assert_runs(OLD);
    // Then the installed one is still the newest one.
    online.set_artifact(100, b"", true);
    let change = update(&online).unwrap();
    assert!(change.notes[0].contains("already installed"), "{change:?}");
}

/// As before the checks have stored any file. GitHub answers only about 60
/// questions in an hour, so looking must not need one for each run.
#[test]
fn runs_without_files_are_explained_with_few_questions() {
    let online = Online::new();
    online.build(&["1.4.0", "1.3.0", "1.2.0", NEW, OLD]);
    let none = json!({"artifacts": []}).to_string();
    online.server.set("actions/artifacts", 200, none);
    online.server.asked();
    let result = online
        .installation()
        .install_from_channel(None, &from(Channel::Main));
    assert_says(result, "--channel stable installs a release");
    assert_eq!(online.server.asked().len(), 2);
    assert!(!online.scene.root().exists());
}

/// The question asks only for these, but the installer looks again.
#[test]
fn runs_that_prove_nothing_are_ignored() {
    let online = Online::new();
    online.build(&[NEW]);
    let good = json!({
        "id": 110, "head_sha": commit(NEW), "head_branch": "main", "event": "push",
        "conclusion": "success",
    });
    for (key, value) in [
        ("conclusion", json!("failure")),
        ("conclusion", json!(null)),
        ("event", json!("pull_request")),
        ("head_branch", json!("feature")),
        ("head_sha", json!("main")),
    ] {
        let mut run = good.clone();
        run[key] = value;
        let runs = json!({"workflow_runs": [run]}).to_string();
        online
            .server
            .set("actions/workflows/ci.yml/runs", 200, runs);
        let result = online
            .installation()
            .install_from_channel(None, &from(Channel::Main));
        assert_says(result, "stores no build of the main branch");
    }
}

#[test]
fn a_change_of_the_channel_is_remembered() {
    let online = Online::new();
    let installation = online.installation();
    online.publish_newest(NEW);
    online.build(&["1.2.0", NEW]);
    let stable = from(Channel::Stable);
    installation.install_from_channel(None, &stable).unwrap();
    installation.update(None, &from(Channel::Main)).unwrap();
    online.scene.assert_runs("1.2.0");
    online.build(&["1.3.0", "1.2.0"]);
    update(&online).unwrap();
    online.scene.assert_runs("1.3.0");
    // Back at the releases, the newer version stays until one is newer than that.
    installation.update(None, &stable).unwrap();
    online.scene.assert_runs("1.3.0");
    online.build(&["1.5.0", "1.3.0"]);
    update(&online).unwrap();
    online.scene.assert_runs("1.3.0");
    online.publish_newest("1.4.0");
    update(&online).unwrap();
    online.scene.assert_runs("1.4.0");
}

#[test]
fn a_failed_download_changes_nothing() {
    let online = Online::new();
    let installation = online.installation();
    online.build(&[OLD]);
    let main = from(Channel::Main);
    installation.install_from_channel(None, &main).unwrap();
    online.build(&[NEW, OLD]);
    online.publish_newest(NEW);
    let stable = from(Channel::Stable);

    fs::write(online.scene.path("artifact-110"), "something else").unwrap();
    assert_says(update(&online), "does not have the checksum");
    online.server.set("files/1.1.0", 200, "something else");
    let result = installation.update(None, &stable);
    assert_says(result, "does not have the checksum");
    online.server.set("files/1.1.0", 500, "");
    assert_says(installation.update(None, &stable), "the error 500");
    online.server.set("releases/latest", 403, "");
    let result = installation.update(None, &stable);
    assert_says(result, "no more questions from this network");
    online.server.set("releases/latest", 200, "<html>");
    let result = installation.update(None, &stable);
    assert_says(result, "unexpected answer");

    // The right checksum, but the content of another commit.
    let other = online.archive("3.0.0");
    online.set_artifact(110, &other, false);
    fs::write(online.scene.path("artifact-110"), other).unwrap();
    assert_says(update(&online), "GitHub gave version 3.0.0");

    // The right commit, but another version than the release says.
    online
        .server
        .set("files/1.1.0", 200, online.archive("3.0.0"));
    let release = online.publish("3.0.0").to_string();
    let release = release.replace("v3.0.0", "v3.0.1");
    online.server.set("releases/latest", 200, release);
    online.server.set("commits/v3.0.1", 200, commit("3.0.0"));
    let result = installation.update(None, &stable);
    assert_says(result, "GitHub gave version 3.0.0");

    online.scene.tool("gh", "#!/bin/sh\nexit 4\n");
    assert_says(update(&online), "gh auth login");
    online
        .scene
        .tool("gh", "#!/bin/sh\necho 'no luck' >&2\nexit 1\n");
    assert_says(update(&online), "no luck");
    online.scene.assert_runs(OLD);
    assert_eq!(online.scene.versions().len(), 1);
    assert_eq!(installation.status().unwrap().channel, Some(Channel::Main));
}

#[test]
fn missing_programs_and_a_missing_network_are_named() {
    let online = Online::new();
    online.build(&[NEW]);
    let main = from(Channel::Main);
    let install = |computer| {
        let installation = Scene::with_computer(computer, Arc::new(|_, _| Ok(())));
        installation.install_from_channel(None, &main)
    };
    let tools = online.scene.path("few");
    fs::create_dir(&tools).unwrap();
    let few = || Computer {
        search: tools.clone().into(),
        ..online.computer()
    };
    assert_says(install(few()), "the program curl is needed");
    symlink("/usr/bin/curl", tools.join("curl")).unwrap();
    assert_says(install(few()), "the program gh is needed");
    let offline = Scene::computer(online.scene.home.path());
    assert_says(install(offline), "GitHub cannot be reached");
}

#[test]
fn the_state_is_known_without_a_network() {
    let scene = Scene::new();
    let release = scene.release(NEW);
    let installation = scene.installation();
    installation
        .install(&release, &from(Channel::Main))
        .unwrap();
    let status = installation.status().unwrap();
    assert!(status.active.unwrap().manifest.is_ok());
    assert_eq!(status.channel, Some(Channel::Main));
    let error = installation.find_update_quickly().unwrap_err();
    assert!(matches!(error, Error::Online(_)), "{error}");
}

/// Whoever asks for the state does not wait as long as whoever wants an update.
#[test]
fn the_state_does_not_wait_long_for_an_answer() {
    let scene = Scene::new();
    // Nobody ever accepts the connection.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let computer = Computer {
        api: format!("http://{}", listener.local_addr().unwrap()),
        ..Scene::computer(scene.home.path())
    };
    let installation = Scene::with_computer(computer, Arc::new(|_, _| Ok(())));
    installation
        .install(&scene.release(NEW), &from(Channel::Stable))
        .unwrap();
    let begin = Instant::now();
    let error = installation.find_update_quickly().unwrap_err();
    assert!(
        error.to_string().contains("did not answer in time"),
        "{error}"
    );
    assert!(begin.elapsed() < Duration::from_secs(15));
}

#[test]
fn a_file_has_no_channel_until_one_is_named() {
    let online = Online::new();
    let installation = online.installation();
    let release = online.scene.release(OLD);
    let default = Options::default();
    installation.install(&release, &default).unwrap();
    online.publish_newest(NEW);
    assert_says(update(&online), "--channel");
    let program = online.scene.active().join("cam-recorder");
    fs::remove_file(&program).unwrap();
    assert_says(installation.repair(), "installed from a file");
    installation.update(None, &from(Channel::Stable)).unwrap();
    online.scene.assert_runs(NEW);
}

#[test]
fn a_repair_loads_the_same_version_again() {
    for channel in [Channel::Stable, Channel::Main] {
        let online = Online::new();
        let installation = online.installation();
        online.publish_newest(OLD);
        online.build(&[OLD]);
        let options = from(channel);
        installation.install_from_channel(None, &options).unwrap();
        online.publish_newest(NEW);
        online.build(&[NEW, OLD]);

        assert!(installation.plan_repair().unwrap().is_empty());
        let change = installation.repair().unwrap();
        assert_eq!(change.notes, ["everything was in order"]);
        let command = online.scene.path("bin/cam-recorder");
        fs::remove_file(&command).unwrap();
        assert!(installation.plan_repair().unwrap()[0].contains("create"));
        installation.repair().unwrap();
        online.scene.assert_runs(OLD);

        let damages: [fn(&Path); 2] = [
            |version| fs::remove_file(version.join("cam-recorder")).unwrap(),
            |version| fs::write(version.join(MANIFEST), "{}").unwrap(),
        ];
        for damage in damages {
            damage(&online.scene.active());
            let plan = installation.plan_repair().unwrap();
            assert!(plan[0].contains("again, because"), "{plan:?}");
            installation.repair().unwrap();
            online.scene.assert_runs(OLD);
            let status = installation.status().unwrap();
            assert!(status.active.unwrap().manifest.is_ok());
        }

        // If that is impossible, whatever still works goes on working.
        fs::remove_file(online.scene.active().join("cam-recorder-viewer")).unwrap();
        let mut computer = online.computer();
        computer.api = "http://127.0.0.1:9".to_owned();
        let offline = Scene::with_computer(computer, Arc::new(|_, _| Ok(())));
        assert_says(offline.repair(), "cannot be reached");
        assert_eq!(online.scene.runs("cam-recorder"), "cam-recorder 1.0.0");
    }
}

#[test]
fn a_preview_changes_nothing() {
    let online = Online::new();
    let installation = online.installation();
    online.publish_newest(OLD);
    let stable = from(Channel::Stable);
    let source = Source::Channel(None);
    let plan = installation.plan_install(&source, &stable).unwrap();
    assert!(plan[0].contains("install release 1.0.0"), "{plan:?}");
    assert!(!online.scene.root().exists());
    let result = installation.plan_uninstall();
    assert!(matches!(result, Err(Error::NotInstalled(_))));

    installation.install_from_channel(None, &stable).unwrap();
    online.publish_newest(NEW);
    let plan = installation.plan_install(&source, &stable).unwrap();
    assert!(plan[1].contains("remove version 1.0.0"), "{plan:?}");
    let plan = installation.plan_uninstall().unwrap();
    assert!(plan.iter().any(|step| step.contains("bin/cam-recorder")));
    online.scene.assert_runs(OLD);
}

/// The way out that the message names, also if there is nothing newer.
#[test]
fn a_channel_helps_after_lost_settings() {
    let online = Online::new();
    let installation = online.installation();
    online.publish_newest(OLD);
    let commands = online.scene.path("own");
    let options = Options {
        commands: Some(commands.clone()),
        ..from(Channel::Stable)
    };
    for version in [OLD, NEW] {
        online.publish_newest(version);
        installation.install_from_channel(None, &options).unwrap();
        fs::remove_file(online.scene.root().join("settings.json")).unwrap();
        for result in [
            update(&online),
            installation.uninstall(),
            installation.repair(),
            installation.install_from_channel(None, &from(Channel::Stable)),
        ] {
            assert_says(result, "--command-directory");
        }
        installation.install_from_channel(None, &options).unwrap();
        assert_eq!(names(&commands).len(), 2);
        assert!(!online.scene.path("bin").exists());
        update(&online).unwrap();
    }
    assert_eq!(installation.uninstall().unwrap().notes, [""; 0]);
    assert!(names(&commands).is_empty());
}

/// Also if there is nothing newer, naming a directory creates the commands there.
#[test]
fn another_directory_for_the_newest_version() {
    let online = Online::new();
    let installation = online.installation();
    online.publish_newest(OLD);
    let scene = &online.scene;
    let within = |directory: &str| Options {
        commands: Some(scene.path(directory)),
        ..from(Channel::Stable)
    };
    installation
        .install_from_channel(None, &within("disk/own"))
        .unwrap();
    fs::rename(scene.path("disk"), scene.path("away")).unwrap();
    assert_says(update(&online), "--command-directory");
    // A name that is taken there leaves everything as it was.
    let settings = scene.root().join("settings.json");
    let before = fs::read(&settings).unwrap();
    fs::create_dir(scene.path("bin")).unwrap();
    fs::write(scene.path("bin/cam-recorder-viewer"), "mine").unwrap();
    assert_says(
        installation.install_from_channel(None, &within("bin")),
        "belongs to another program",
    );
    assert_eq!(fs::read(&settings).unwrap(), before);
    assert_eq!(names(&scene.path("bin")), ["cam-recorder-viewer"]);
    fs::remove_file(scene.path("bin/cam-recorder-viewer")).unwrap();

    let change = installation.install_from_channel(None, &within("bin"));
    let notes = change.unwrap().notes;
    assert!(notes.iter().any(|note| note.contains("had no command")));
    scene.assert_runs(OLD);
}

/// The usual directory was deleted, but there is no newer version.
#[test]
fn missing_commands_of_the_newest_version() {
    let online = Online::new();
    let installation = online.installation();
    online.publish_newest(OLD);
    let stable = from(Channel::Stable);
    installation.install_from_channel(None, &stable).unwrap();
    let source = Source::Channel(None);
    let plan = installation.plan_install(&source, &stable).unwrap();
    assert!(plan[0].contains("change nothing"), "{plan:?}");
    fs::remove_dir_all(online.scene.path("bin")).unwrap();
    let plan = installation.plan_install(&source, &stable).unwrap();
    assert!(plan[1].contains("bin/cam-recorder"), "{plan:?}");
    assert!(plan[3].contains("install nothing"), "{plan:?}");
    let notes = update(&online).unwrap().notes;
    assert!(notes[0].contains("already installed"), "{notes:?}");
    assert!(notes[1].contains("had no command"), "{notes:?}");
    online.scene.assert_runs(OLD);
}

/// A release with the same version number from another commit.
fn other_commit(scene: &Scene) -> PathBuf {
    let path = scene.release(OLD);
    let mut manifest = Manifest::from_bytes(&fs::read(path.join(MANIFEST)).unwrap()).unwrap();
    manifest.commit = commit(NEW);
    for (name, record) in &mut manifest.files {
        let program = path.join(name);
        write_program(
            &program,
            version_script(name, OLD).replace(&commit(OLD), &manifest.commit),
        );
        *record = FileRecord::of(&program).unwrap();
    }
    fs::write(path.join(MANIFEST), manifest.to_bytes()).unwrap();
    path
}

#[test]
fn a_diverged_commit_cannot_be_followed_to_main_by_retrying() {
    let scene = Scene::with_old();
    scene.tool(
        "curl",
        r#"#!/bin/sh
echo '{"status":"diverged"}'
printf 200
"#,
    );
    let error = scene
        .installation()
        .install_loaded(&scene.release(NEW), &from(Channel::Main))
        .unwrap_err()
        .to_string();
    assert!(error.contains("Uninstall first"), "{error}");
    assert!(!error.contains("Try again"), "{error}");
    scene.assert_runs(OLD);
}

#[test]
fn several_versions_without_current_need_a_choice_that_works_offline() {
    let scene = Scene::with_old();
    let installation = scene.installation();
    let keep = crate::running::lock_version(&scene.active()).unwrap();
    let release = scene.release(NEW);
    installation
        .install(&release, &from(Channel::Main))
        .unwrap();
    drop(keep);
    assert_eq!(scene.versions().len(), 2);
    fs::remove_file(scene.root().join("current")).unwrap();
    for result in [
        installation.repair().map(drop),
        installation.plan_repair().map(drop),
        installation.update(None, &Options::default()).map(drop),
    ] {
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("file") && error.contains("uninstall"),
            "{error}"
        );
        assert!(!error.contains("--version"), "{error}");
    }
    installation.install(&release, &Options::default()).unwrap();
    scene.assert_runs(NEW);
}

#[test]
fn an_unknown_comparison_keeps_the_installed_version() {
    for reply in [
        "404",
        "422",
        r#"{"status":"unknown"}
200"#,
    ] {
        let scene = Scene::with_old();
        scene.tool("curl", &format!("#!/bin/sh\nprintf '%s' '{reply}'\n"));
        let installation = scene.installation();
        let other = other_commit(&scene);
        let stable = from(Channel::Stable);
        let before = scene.active();
        for result in [
            installation
                .plan_install(&Source::Loaded(other.clone()), &stable)
                .map(drop),
            installation.install_loaded(&other, &stable).map(drop),
        ] {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("--version"), "{error}");
        }
        assert_eq!(scene.active(), before);
        scene.assert_runs(OLD);
    }
}

#[test]
fn a_higher_release_number_needs_no_comparison() {
    let scene = Scene::with_old();
    scene.tool("curl", "#!/bin/sh\nexit 6\n");
    let installation = scene.installation();
    installation
        .install_loaded(&scene.release(NEW), &from(Channel::Stable))
        .unwrap();
    scene.assert_runs(NEW);
}

#[test]
fn a_missing_current_link_does_not_allow_a_downgrade() {
    let scene = Scene::new();
    let installation = scene.installation();
    let stable = from(Channel::Stable);
    installation.install(&scene.release(NEW), &stable).unwrap();
    fs::remove_file(scene.root().join("current")).unwrap();
    let old = scene.release(OLD);
    let plan = installation
        .plan_install(&Source::Loaded(old.clone()), &stable)
        .unwrap();
    assert!(
        plan.iter().any(|line| line.contains("active again")),
        "{plan:?}"
    );
    let change = installation.install_loaded(&old, &stable).unwrap();
    assert!(change.notes[0].contains("older"), "{change:?}");
    scene.assert_runs(NEW);
}

#[test]
fn replacing_a_commit_of_the_same_version_is_announced() {
    let scene = Scene::with_old();
    let installation = scene.installation();
    let other = other_commit(&scene);
    let plan = installation
        .plan_install(&Source::File(other.clone()), &Options::default())
        .unwrap();
    let change = installation.install(&other, &Options::default()).unwrap();
    for notes in [plan, change.notes] {
        assert!(
            notes
                .iter()
                .any(|text| text.contains("older") && text.contains(&commit(NEW)[..12])),
            "{notes:?}"
        );
    }
}

#[test]
fn a_preview_refuses_foreign_commands_for_loaded_archives_and_repairs() {
    let scene = Scene::with_old();
    let installation = scene.installation();
    let command = scene.path("bin/cam-recorder");
    fs::remove_file(&command).unwrap();
    fs::write(&command, "mine").unwrap();
    let stable = from(Channel::Stable);
    let release = scene.release(NEW);
    for result in [
        installation.plan_repair().map(drop),
        installation.repair().map(drop),
        installation
            .plan_install(&Source::Loaded(release.clone()), &stable)
            .map(drop),
        installation.install_loaded(&release, &stable).map(drop),
    ] {
        assert!(
            matches!(result, Err(Error::ForeignCommand { .. })),
            "{result:?}"
        );
    }
    assert_eq!(fs::read(command).unwrap(), b"mine");
}

/// The last build can still be active although GitHub discarded its archive.
#[test]
fn an_expired_build_cannot_repair_a_damaged_installation() {
    let scene = Scene::with_old();
    let installation = scene.installation();
    let run = json!({"id":1, "head_sha": commit(OLD), "head_branch":"main", "event":"push", "conclusion":"success"});
    let runs = json!({"workflow_runs":[run]});
    let script = format!(
        r#"#!/bin/sh
case "$*" in
    */runs\?*) echo '{runs}' ;;
    */artifacts\?*) echo '{{"artifacts":[]}}' ;;
    *) exit 6 ;;
esac
printf 200
"#
    );
    scene.tool("curl", &script);
    fs::remove_file(scene.active().join("cam-recorder")).unwrap();
    let main = from(Channel::Main);
    for result in [
        installation
            .plan_install(&Source::Channel(None), &main)
            .map(drop),
        installation.update(None, &main).map(drop),
    ] {
        let error = result.unwrap_err().to_string();
        assert!(error.contains("does not store"), "{error}");
    }
}

/// Only the release metadata is available. The comparison cannot be reached.
fn offer_release(scene: &Scene, version: &str, hash: &str) {
    let release = json!({"tag_name":format!("v{version}"), "assets":[{
        "name":asset(), "size":1, "browser_download_url":"unused"
    }]});
    scene.tool(
        "curl",
        &format!(
            r#"#!/bin/sh
case "$*" in
    */releases/tags/v{version}*) echo '{release}' ;;
    */commits/v{version}*) echo '{hash}' ;;
    *) exit 6 ;;
esac
printf 200
"#
        ),
    );
}

#[test]
fn a_named_release_may_be_older_when_the_commits_cannot_be_compared() {
    let scene = Scene::with_old();
    offer_release(&scene, OLD, &commit(NEW));
    let plan = scene
        .installation()
        .plan_update(Some(OLD.to_owned()), &Options::default())
        .unwrap();
    assert!(
        plan.iter().any(|line| line.contains("may be older")),
        "{plan:?}"
    );
}

#[test]
fn a_named_older_release_is_announced_without_a_comparison() {
    let scene = Scene::new();
    let installation = scene.installation();
    installation
        .install(&scene.release(NEW), &from(Channel::Stable))
        .unwrap();
    offer_release(&scene, OLD, &commit(OLD));
    let source = Source::Channel(Some(OLD.to_owned()));
    let plan = installation
        .plan_install(&source, &Options::default())
        .unwrap();
    assert!(
        plan.iter()
            .any(|line| line.contains("is older than version")),
        "{plan:?}"
    );
}

#[test]
fn a_repair_checks_the_commit_of_the_release() {
    let scene = Scene::new();
    let installation = scene.installation();
    installation
        .install(&scene.release(OLD), &from(Channel::Stable))
        .unwrap();
    fs::remove_file(scene.active().join("cam-recorder")).unwrap();
    offer_release(&scene, OLD, &commit(NEW));
    assert_says(installation.repair(), "is not from commit");
}

/// A single stored build, also in response to a query by short commit.
fn offer_main(scene: &Scene, hash: &str) {
    let run = json!({"id":1, "head_sha":hash, "head_branch":"main", "event":"push", "conclusion":"success"});
    let runs = json!({"workflow_runs":[run]});
    let files = json!({"artifacts":[{"id":1,"name":asset(),"expired":false,"size_in_bytes":1,"workflow_run":{"id":1}}]});
    scene.tool(
        "curl",
        &format!(
            r#"#!/bin/sh
case "$*" in
    */commits/*) echo '{hash}' ;;
    */runs\?*) echo '{runs}' ;;
    */artifacts\?*) echo '{files}' ;;
    *) exit 6 ;;
esac
printf 200
"#
        ),
    );
}

#[test]
fn a_repair_checks_the_full_commit_of_a_main_build() {
    let scene = Scene::new();
    let installation = scene.installation();
    installation
        .install(&scene.release(OLD), &from(Channel::Main))
        .unwrap();
    fs::remove_file(scene.active().join("cam-recorder")).unwrap();
    offer_main(&scene, &commit(NEW));
    let error = installation.plan_repair().unwrap_err().to_string();
    assert!(error.contains(&commit(OLD)[..12]), "{error}");
}

#[test]
fn a_damaged_main_build_without_gh_can_be_replaced_by_a_named_release() {
    let scene = Scene::new();
    let mut computer = Scene::computer(scene.home.path());
    computer.search = scene.path("tools").into();
    let installation = Scene::with_computer(computer, Arc::new(|_, _| Ok(())));
    installation
        .install(&scene.release(NEW), &from(Channel::Main))
        .unwrap();
    fs::remove_file(scene.active().join("cam-recorder")).unwrap();
    offer_main(&scene, &commit(NEW));
    let release = scene.release(OLD);
    let stable = from(Channel::Stable);
    let plan = installation.plan_install(&Source::Loaded(release.clone()), &stable);
    let error = installation
        .install_loaded(&release, &stable)
        .unwrap_err()
        .to_string();
    assert_eq!(plan.unwrap_err().to_string(), error);
    assert_eq!(installation.plan_repair().unwrap_err().to_string(), error);
    assert!(
        error.contains("gh") && error.contains("--version"),
        "{error}"
    );
}

#[test]
fn a_repair_checks_a_kept_camera_program_before_starting_it() {
    let scene = Scene::new();
    let installation = scene.installation();
    let options = Options {
        cameras: Cameras::Ready(scene.camera_program(OLD, "5.11.10")),
        ..from(Channel::Stable)
    };
    installation.install(&scene.release(OLD), &options).unwrap();
    offer_release(&scene, OLD, &commit(OLD));
    let camera = scene.active().join(CAMERA_PROGRAM);
    let started = scene.path("started");
    let script = fs::read_to_string(&camera).unwrap();
    write_program(&camera, format!("{script}touch '{}'\n", started.display()));
    let plan = installation.plan_repair().unwrap();
    assert!(
        plan.iter()
            .any(|step| step.contains("build the camera program")),
        "{plan:?}"
    );
    installation.repair().unwrap_err();
    assert!(!started.exists());

    let _recorder = running::Recorder::start(&scene.active(), false);
    for result in [
        installation.plan_repair().map(drop),
        installation
            .plan_update(Some(OLD.to_owned()), &Options::default())
            .map(drop),
        installation
            .install_loaded(&scene.release(OLD), &from(Channel::Stable))
            .map(drop),
    ] {
        assert!(matches!(result, Err(Error::Running { .. })), "{result:?}");
    }
}

#[test]
fn a_repair_explains_how_to_keep_the_installed_sdk() {
    let scene = Scene::new();
    let options = Options {
        cameras: Cameras::Ready(scene.camera_program(OLD, "5.11.10")),
        ..Options::default()
    };
    scene
        .installation()
        .install(&scene.release(OLD), &options)
        .unwrap();
    let sdk = scene.path("FramegrabberSDK5.12.0");
    fs::create_dir_all(sdk.join("include")).unwrap();
    fs::create_dir(sdk.join("lib64")).unwrap();
    fs::write(sdk.join("include/basler_fg.h"), "").unwrap();
    let computer = Computer {
        sdk: Some(sdk),
        ..Scene::computer(scene.home.path())
    };
    let installation = Scene::with_computer(computer, Arc::new(|_, _| Ok(())));
    for result in [
        installation.repair().map(drop),
        installation.plan_repair().map(drop),
    ] {
        let error = result.unwrap_err().to_string();
        assert!(error.contains("unset BASLER_FG_SDK_DIR"), "{error}");
        assert!(error.contains("set -e BASLER_FG_SDK_DIR"), "{error}");
    }
    scene.installation().repair().unwrap();
}

#[test]
fn an_update_preview_can_restore_the_only_version_without_current() {
    #[derive(clap::Parser)]
    struct Program {
        #[command(flatten)]
        arguments: UpdateArguments,
    }
    let scene = Scene::with_old();
    fs::remove_file(scene.root().join("current")).unwrap();
    offer_release(&scene, OLD, &commit(OLD));
    let arguments =
        <Program as clap::Parser>::parse_from(["update", "--dry-run", "--version", OLD]).arguments;
    let installation = scene.installation();
    let (plan, _) = maintenance::update(&installation, &arguments, "cam-recorder self").unwrap();
    assert!(plan.contains("active again"), "{plan}");
    assert!(!scene.root().join("current").is_symlink());
    installation
        .update(Some(OLD.to_owned()), &Options::default())
        .unwrap();
    scene.assert_runs(OLD);
}

#[test]
fn a_named_file_still_warns_of_a_downgrade_after_losing_current() {
    let scene = Scene::new();
    let installation = scene.installation();
    let options = Options::default();
    installation.install(&scene.release(NEW), &options).unwrap();
    fs::remove_file(scene.root().join("current")).unwrap();
    let old = scene.release(OLD);
    let plan = installation
        .plan_install(&Source::File(old.clone()), &options)
        .unwrap();
    let change = installation.install(&old, &options).unwrap();
    for notes in [plan, change.notes] {
        assert!(
            notes.iter().any(|note| note.contains("older than")),
            "{notes:?}"
        );
    }
    scene.assert_runs(OLD);
}
