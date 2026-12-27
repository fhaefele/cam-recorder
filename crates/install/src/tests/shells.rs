//! What is written into the startup files, tried in the real shells.

use std::os::unix::fs::MetadataExt;

use super::*;

const OWN: &str = "# mine\nalias ll='ls -l'\n";

fn all() -> Options {
    let setup = |shell| ShellSetup {
        shell,
        completion: true,
        search_path: true,
    };
    Options {
        shells: Shell::ALL.map(setup).to_vec(),
        ..Options::default()
    }
}

fn startup_files(scene: &Scene) -> [PathBuf; 3] {
    [".bashrc", ".zshrc", "config/fish/conf.d/cam-recorder.fish"].map(|file| scene.path(file))
}

/// A release whose programs answer the question for completion code.
fn release(scene: &Scene, version: &str) -> PathBuf {
    let names = ["cam-recorder", "cam-recorder-viewer"];
    let release = scene.release(version);
    for name in names {
        let script = format!(
            "#!/bin/sh\nif [ \"$1 $2\" = 'self completion' ]; then\n\
             echo \"echo completed {name} in $3\"\n\
             else echo '{name} {version}'; echo 'commit {}'; fi\n",
            commit(version)
        );
        write_program(&release.join(name), &script);
    }
    write_manifest(&release, version, &names);
    release
}

/// What an interactive shell prints when it starts and then calls the recorder.
fn start(scene: &Scene, shell: Shell) -> String {
    let output = Command::new(shell.to_string())
        .args(["-i", "-c", "cam-recorder"])
        .env_clear()
        .env("HOME", scene.home.path())
        .env("XDG_CONFIG_HOME", scene.path("config"))
        .env("XDG_DATA_HOME", scene.path("shell-data"))
        .env("XDG_CACHE_HOME", scene.path("shell-cache"))
        .env("PATH", "/usr/bin:/bin")
        .env("TERM", "dumb")
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap()
}

/// Shells that this computer does not have cannot be tried.
fn installed_shells(scene: &Scene) -> Vec<Shell> {
    let computer = Scene::computer(scene.home.path());
    let is_installed = |shell: &Shell| computer.has_program(&shell.to_string());
    Shell::ALL.into_iter().filter(is_installed).collect()
}

#[test]
fn a_new_shell_finds_and_completes_the_commands() {
    let scene = Scene::new();
    // Otherwise the bash of some systems greets a new user.
    fs::write(scene.path(".hushlogin"), "").unwrap();
    // A directory with everything that quoting can get wrong.
    let options = Options {
        commands: Some(scene.path("it's $HOME \"b\\in\"")),
        ..all()
    };
    let installation = scene.installation();
    let change = installation
        .install(&release(&scene, OLD), &options)
        .unwrap();
    assert_eq!(change.notes.len(), 4, "{change:?}");
    let shells = installed_shells(&scene);
    assert!(shells.contains(&Shell::Bash));
    for shell in shells {
        let printed = start(&scene, shell);
        for expected in [
            format!("completed cam-recorder in {shell}"),
            format!("completed cam-recorder-viewer in {shell}"),
            format!("cam-recorder {OLD}"),
        ] {
            assert!(printed.contains(&expected), "{shell}: {printed}");
        }
    }
    // Shells still start if the programs are gone.
    fs::remove_dir_all(scene.path("it's $HOME \"b\\in\"")).unwrap();
    fs::remove_dir_all(scene.root()).unwrap();
    for shell in installed_shells(&scene) {
        assert_eq!(start(&scene, shell), "", "{shell}");
    }
}

/// The directory for the commands can also have a recorder from elsewhere.
#[test]
fn a_new_shell_starts_no_program_of_somebody_else() {
    let scene = Scene::new();
    fs::write(scene.path(".hushlogin"), "").unwrap();
    let release = release(&scene, OLD);
    fs::remove_file(release.join("cam-recorder")).unwrap();
    write_manifest(&release, OLD, &["cam-recorder-viewer"]);
    let called = scene.path("called");
    let foreign = scene.path("bin/cam-recorder");
    fs::create_dir(scene.path("bin")).unwrap();
    let script = format!("#!/bin/sh\necho \"$*\" >>'{}'\n", called.display());
    write_program(&foreign, script);
    scene.installation().install(&release, &all()).unwrap();
    for file in startup_files(&scene) {
        let written = fs::read_to_string(file).unwrap();
        assert!(
            written.contains("/current/cam-recorder-install' uninstall"),
            "{written}"
        );
    }
    for shell in installed_shells(&scene) {
        let printed = start(&scene, shell);
        let expected = format!("completed cam-recorder-viewer in {shell}\n");
        assert_eq!(printed, expected);
        // Only the test itself has called it, without any arguments.
        assert_eq!(fs::read_to_string(&called).unwrap(), "\n", "{shell}");
        fs::remove_file(&called).unwrap();
    }
}

#[test]
fn everything_else_in_the_files_stays() {
    for content in [Some(OWN), Some("no line break at the end"), Some(""), None] {
        let scene = Scene::new();
        let files = startup_files(&scene);
        let bashrc = &files[0];
        if let Some(content) = content {
            fs::write(bashrc, content).unwrap();
            fs::set_permissions(bashrc, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let installation = scene.installation();
        let release_old = release(&scene, OLD);
        let only_path = ShellSetup {
            shell: Shell::Bash,
            completion: false,
            search_path: true,
        };
        let options = Options {
            shells: vec![only_path],
            ..Options::default()
        };
        installation.install(&release_old, &options).unwrap();
        let shorter = fs::read_to_string(bashrc).unwrap();
        assert!(shorter.contains("PATH") && !shorter.contains("completion bash"));
        // With other wishes the block changes in its place.
        installation.install(&release_old, &all()).unwrap();
        let written = fs::read_to_string(bashrc).unwrap();
        assert!(written.contains("PATH") && written.contains("completion bash"));
        assert!(written.starts_with(content.unwrap_or_default()));
        // Its last line does not continue in the first one of the installer.
        assert!(written.lines().any(|line| line == "# >>> cam-recorder >>>"));
        // Neither again nor by an update.
        installation.install(&release_old, &all()).unwrap();
        installation
            .install(&release(&scene, NEW), &Options::default())
            .unwrap();
        assert_eq!(fs::read_to_string(bashrc).unwrap(), written);

        installation.uninstall().unwrap();
        let left = fs::read_to_string(bashrc).ok();
        assert_eq!(left.as_deref(), content);
        if content.is_some() {
            let mode = bashrc.metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(!files[1].exists() && !files[2].exists());
    }
}

/// The line break that the installer has added then separates two lines of the person.
#[test]
fn lines_around_the_own_ones_stay_apart() {
    let scene = Scene::new();
    let file = scene.path(".bashrc");
    let content = || fs::read_to_string(&file).unwrap();
    let release = release(&scene, OLD);
    let installation = scene.installation();
    for (added, expected) in [
        ("", "export FIRST=1"),
        ("export SECOND=2\n", "export FIRST=1\nexport SECOND=2\n"),
    ] {
        fs::write(&file, "export FIRST=1").unwrap();
        installation.install(&release, &all()).unwrap();
        fs::write(&file, content() + added).unwrap();
        installation.uninstall().unwrap();
        assert_eq!(content(), expected);
    }
}

#[test]
fn a_repair_separates_its_lines_from_a_file_that_is_another_one_now() {
    let scene = Scene::new();
    let file = scene.path(".bashrc");
    let content = || fs::read_to_string(&file).unwrap();
    let installation = scene.installation();
    fs::write(&file, "export FIRST=1\n").unwrap();
    installation.install(&release(&scene, OLD), &all()).unwrap();
    // Its last line has no end.
    fs::write(&file, "export FIRST=2").unwrap();
    installation.repair().unwrap();
    assert!(content().starts_with("export FIRST=2\n# >>>"));
    fs::write(&file, content() + "export SECOND=2\n").unwrap();
    installation.uninstall().unwrap();
    assert_eq!(content(), "export FIRST=2\nexport SECOND=2\n");
}

#[test]
fn lines_that_a_person_changed_stay() {
    let scene = Scene::new();
    let [bashrc, zshrc, fish] = startup_files(&scene);
    let installation = scene.installation();
    installation.install(&release(&scene, OLD), &all()).unwrap();
    let changed = fs::read_to_string(&bashrc)
        .unwrap()
        .replace("if [ -x", "if [ -e");
    fs::write(&bashrc, &changed).unwrap();
    fs::write(&zshrc, OWN).unwrap();

    let status = installation.status().unwrap();
    let states: Vec<_> = status
        .shells
        .into_iter()
        .map(|(_, _, state)| state.unwrap())
        .collect();
    assert_eq!(
        states,
        [BlockState::Changed, BlockState::Missing, BlockState::Intact]
    );
    // A new wish for the changed one is refused, and only that.
    let change = installation.install(&release(&scene, NEW), &all()).unwrap();
    let is_refused = |note: &String| note.contains("bash was not set up");
    assert!(change.notes.iter().any(is_refused), "{change:?}");
    fs::write(&zshrc, OWN).unwrap();
    let change = installation.repair().unwrap();
    assert!(
        change
            .notes
            .iter()
            .any(|note| note.contains("zsh is set up again"))
    );
    assert!(
        change
            .notes
            .iter()
            .any(|note| note.contains("bash in") && note.contains("changed"))
    );

    let change = installation.uninstall().unwrap();
    assert!(change.notes[0].contains("stay as they are"), "{change:?}");
    assert_eq!(fs::read_to_string(&bashrc).unwrap(), changed);
    assert_eq!(fs::read_to_string(&zshrc).unwrap(), OWN);
    assert!(!fish.exists());

    // A later installation does not know these lines, so it does not touch them.
    let change = installation.install(&release(&scene, NEW), &all()).unwrap();
    assert!(change.notes.iter().any(is_refused), "{change:?}");
    assert_eq!(fs::read_to_string(&bashrc).unwrap(), changed);
}

#[test]
fn a_link_to_a_startup_file_stays_a_link() {
    let scene = Scene::new();
    let [bashrc, zshrc, _] = startup_files(&scene);
    fs::create_dir(scene.path("dotfiles")).unwrap();
    let real = scene.path("dotfiles/bashrc");
    fs::write(&real, OWN).unwrap();
    symlink("dotfiles/bashrc", &bashrc).unwrap();
    symlink("nowhere", &zshrc).unwrap();
    let installation = scene.installation();
    let change = installation.install(&release(&scene, OLD), &all()).unwrap();
    let is_refused = |note: &String| note.contains("a link to a file that is missing");
    assert!(change.notes.iter().any(is_refused), "{change:?}");
    assert!(
        fs::read_to_string(&real)
            .unwrap()
            .contains(">>> cam-recorder")
    );
    installation.uninstall().unwrap();
    assert!(bashrc.symlink_metadata().unwrap().is_symlink());
    assert_eq!(fs::read_to_string(&real).unwrap(), OWN);
    assert!(!scene.path("nowhere").exists());
}

/// The installer could write into it only with special rights.
#[test]
fn a_startup_file_of_another_user_stays() {
    let scene = Scene::new();
    let other = Path::new("/etc/passwd");
    let own = rustix::process::geteuid().as_raw();
    assert_ne!(other.metadata().unwrap().uid(), own, "run this as a user");
    symlink(other, scene.path(".bashrc")).unwrap();
    let installation = scene.installation();
    let release = release(&scene, OLD);
    let notes = installation.install(&release, &all()).unwrap().notes;
    let is_told = |note: &String| note.contains("it belongs to another user");
    assert!(notes.iter().any(is_told), "{notes:?}");
    assert!(scene.path(".bashrc").is_symlink());
}

#[test]
fn a_foreign_file_beside_a_startup_file_stays() {
    let precious = "mine\n# >>> cam-recorder >>>\n";
    let scene = Scene::new();
    fs::write(scene.path(".bashrc"), OWN).unwrap();
    let foreign = scene.path(".bashrc.cam-recorder-new");
    fs::write(&foreign, precious).unwrap();
    let installation = scene.installation();
    let release = release(&scene, OLD);
    // The programs work without the shell, so only that is missing.
    let notes = installation.install(&release, &all()).unwrap().notes;
    let is_told = |note: &String| note.contains("bash was not set up") && note.contains("Move it");
    assert!(notes.iter().any(is_told), "{notes:?}");
    assert_eq!(fs::read_to_string(scene.path(".bashrc")).unwrap(), OWN);
    assert_eq!(fs::read_to_string(&foreign).unwrap(), precious);

    fs::remove_file(&foreign).unwrap();
    installation.install(&release, &all()).unwrap();
    fs::write(&foreign, precious).unwrap();
    let written = fs::read_to_string(scene.path(".bashrc")).unwrap();
    for error in [
        installation.plan_uninstall().unwrap_err(),
        installation.uninstall().unwrap_err(),
    ] {
        assert!(matches!(&error, Error::Unexpected(path) if *path == foreign));
    }
    assert_eq!(fs::read_to_string(scene.path(".bashrc")).unwrap(), written);
    assert_eq!(fs::read_to_string(&foreign).unwrap(), precious);
    scene.assert_runs(OLD);
}

/// Another program can write into the file while the installer works on it.
#[test]
fn a_startup_file_that_changes_at_the_same_moment_stays() {
    for before in [Some(OWN), None] {
        let scene = Scene::new();
        let bashrc = scene.path(".bashrc");
        if let Some(before) = before {
            fs::write(&bashrc, before).unwrap();
        }
        let with_change = || {
            let bashrc = bashrc.clone();
            let is_it = {
                let bashrc = bashrc.clone();
                move |step, path: &Path| {
                    matches!(step, Step::Rename | Step::Remove) && path == bashrc
                }
            };
            let gate = gate_when(is_it, move || {
                let text = fs::read_to_string(&bashrc).unwrap_or_default();
                fs::write(&bashrc, text + "export MINE=1\n")
            });
            Scene::with_gate(scene.home.path(), gate)
        };
        let told = |notes: &[String]| {
            notes
                .iter()
                .any(|note| note.contains("changed it at the same moment"))
        };
        let release = release(&scene, OLD);
        let notes = with_change().install(&release, &all()).unwrap().notes;
        assert!(told(&notes), "{notes:?}");
        let expected = format!("{}export MINE=1\n", before.unwrap_or_default());
        assert_eq!(fs::read_to_string(&bashrc).unwrap(), expected);

        fs::remove_file(&bashrc).unwrap();
        scene.installation().install(&release, &all()).unwrap();
        let written = fs::read_to_string(&bashrc).unwrap();
        let error = with_change().uninstall().unwrap_err().to_string();
        assert!(error.contains("changed it at the same moment"), "{error}");
        assert!(error.contains("uninstall again"), "{error}");
        scene.assert_runs(OLD);
        let expected = format!("{written}export MINE=1\n");
        assert_eq!(fs::read_to_string(&bashrc).unwrap(), expected);
        let notes = scene.installation().uninstall().unwrap().notes;
        assert_eq!(notes, [""; 0]);
        assert_eq!(fs::read_to_string(&bashrc).unwrap(), "export MINE=1\n");
        assert!(!scene.path(".bashrc.cam-recorder-new").exists());
    }
}

/// Only the settings know the exact lines.
#[test]
fn lines_that_only_lost_settings_knew_are_named() {
    let scene = Scene::new();
    fs::write(scene.path(".bashrc"), OWN).unwrap();
    let installation = scene.installation();
    let release = release(&scene, OLD);
    installation.install(&release, &all()).unwrap();
    let written = fs::read_to_string(scene.path(".bashrc")).unwrap();
    fs::remove_file(scene.root().join("settings.json")).unwrap();
    let error = installation.uninstall().unwrap_err();
    assert!(matches!(error, Error::UnknownCommandDirectory(_)));
    // As the message says.
    let options = Options {
        commands: Some(scene.path("bin")),
        ..Options::default()
    };
    installation.install(&release, &options).unwrap();
    let plan = installation.plan_uninstall().unwrap();
    let notes = installation.uninstall().unwrap().notes;
    for file in startup_files(&scene) {
        let is_told = |note: &String| {
            note.contains(&*file.to_string_lossy()) && note.contains("does not know")
        };
        assert!(plan.iter().any(is_told), "{plan:?}");
        assert!(notes.iter().any(is_told), "{notes:?}");
    }
    assert_eq!(fs::read_to_string(scene.path(".bashrc")).unwrap(), written);
    assert!(!scene.root().exists());
}

/// The lines name the directory, so they follow it.
#[test]
fn the_lines_follow_the_directory_for_the_commands() {
    let scene = Scene::new();
    let installation = scene.installation();
    let setup = ShellSetup {
        shell: Shell::Bash,
        completion: false,
        search_path: true,
    };
    let options = Options {
        commands: Some(scene.path("disk/own")),
        shells: vec![setup],
        ..Options::default()
    };
    let bashrc = scene.path(".bashrc");
    fs::write(&bashrc, OWN).unwrap();
    installation
        .install(&release(&scene, OLD), &options)
        .unwrap();
    fs::rename(scene.path("disk"), scene.path("away")).unwrap();
    let options = Options {
        commands: Some(scene.path("bin")),
        ..Options::default()
    };
    let release = release(&scene, NEW);
    let gate = stop_at(|step, path| step == Step::Rename && path.ends_with("current"));
    Scene::with_gate(scene.home.path(), gate)
        .install(&release, &options)
        .unwrap_err();
    // The next attempt switches versions but cannot replace the shell lines.
    let gate = stop_at(|step, path| step == Step::Rename && path.ends_with(".bashrc"));
    let change = Scene::with_gate(scene.home.path(), gate)
        .install(&release, &options)
        .unwrap();
    assert!(
        change
            .notes
            .iter()
            .any(|note| note.contains("was not set up"))
    );
    let options = Options {
        channel: Some(Channel::Stable),
        ..Options::default()
    };
    let plan = installation
        .plan_install(&Source::Loaded(release.clone()), &options)
        .unwrap();
    let change = installation.install_loaded(&release, &options).unwrap();
    assert!(change.notes.iter().any(|note| note.contains("disk/own")));
    assert!(plan.iter().any(|line| line.contains(".bashrc")), "{plan:?}");
    let text = fs::read_to_string(&bashrc).unwrap();
    assert!(!text.contains("disk/own"), "{text}");
    assert!(
        text.contains(&*scene.path("bin").to_string_lossy()),
        "{text}"
    );
    assert!(!text.contains("self completion"), "{text}");
    installation.uninstall().unwrap();
    assert_eq!(fs::read_to_string(&bashrc).unwrap(), OWN);
}
