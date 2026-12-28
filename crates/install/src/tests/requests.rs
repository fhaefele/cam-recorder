//! Calls that find no newer version, but ask for something or find a damage.

use super::{
    cameras::{add_sdk, cameras, sdk_of_active, set_good_source, with_cameras},
    channels::{Online, from},
    *,
};

fn shells(completion: bool, search_path: bool) -> Options {
    Options {
        shells: vec![ShellSetup {
            shell: Shell::Bash,
            completion,
            search_path,
        }],
        ..Options::default()
    }
}

/// Everything that a call can change.
fn everything(online: &Online) -> Vec<String> {
    let scene = &online.scene;
    let text = |path: &str| fs::read_to_string(scene.path(path)).unwrap_or_default();
    let mut found = vec![
        text("data/cam-recorder-install/settings.json"),
        text(".bashrc"),
        format!("{:?}", fs::read_link(scene.root().join("current")).ok()),
    ];
    for directory in [
        scene.root(),
        scene.root().join("versions"),
        scene.path("bin"),
    ] {
        if directory.exists() {
            found.extend(names(&directory));
        }
    }
    found
}

/// Makes a call after its preview. The preview changes nothing and has all of the
/// `steps`. After the call, nothing is left to do for the same one.
fn call(online: &Online, version: Option<&str>, options: &Options, steps: &[&str]) -> Change {
    let installation = online.installation();
    let version = version.map(ToOwned::to_owned);
    let source = Source::Channel(version.clone());
    let before = everything(online);
    let plan = installation.plan_install(&source, options).unwrap();
    assert_eq!(everything(online), before, "{plan:?}");
    for step in steps {
        assert!(
            plan.iter().any(|own| own.contains(step)),
            "{step}: {plan:?}"
        );
    }
    assert_eq!(
        steps.is_empty(),
        plan[0].contains("change nothing"),
        "{plan:?}"
    );

    let change = installation.update(version, options).unwrap();
    if steps.is_empty() {
        assert_eq!(everything(online), before, "{change:?}");
    }
    let plan = installation.plan_install(&source, options).unwrap();
    assert_eq!(plan.len(), 1, "{plan:?}");
    assert!(plan[0].contains("change nothing"), "{plan:?}");
    online
        .scene
        .assert_runs(change.active.unwrap().split('-').next().unwrap());
    assert!(
        installation
            .status()
            .unwrap()
            .active
            .unwrap()
            .manifest
            .is_ok()
    );
    Change {
        active: None,
        notes: change.notes,
    }
}

fn channel(online: &Online) -> Option<Channel> {
    online.installation().status().unwrap().channel
}

fn installed(channel: Channel) -> Online {
    let online = Online::new();
    online.publish_newest(OLD);
    online.build(&[OLD]);
    let installation = online.installation();
    installation
        .install_from_channel(None, &from(channel))
        .unwrap();
    online
}

#[test]
fn shells_are_set_up_without_a_newer_version() {
    let online = installed(Channel::Stable);
    let bashrc = || fs::read_to_string(online.scene.path(".bashrc")).unwrap();
    call(&online, None, &Options::default(), &[]);
    call(
        &online,
        None,
        &shells(false, true),
        &["set up bash in", "install nothing"],
    );
    assert!(!bashrc().contains("self completion"));
    // What was set up before stays.
    call(&online, None, &shells(true, false), &["set up bash in"]);
    assert!(bashrc().contains("self completion") && bashrc().contains("$PATH"));
    let before = bashrc();
    for (completion, search_path) in [(true, false), (false, true), (true, true)] {
        call(&online, None, &shells(completion, search_path), &[]);
    }
    assert_eq!(bashrc(), before);
}

/// Changed lines stay, and the preview says that as the call does.
#[test]
fn a_preview_names_a_shell_that_cannot_be_set_up() {
    let online = installed(Channel::Stable);
    let changed = "# >>> cam-recorder >>>\nmine\n";
    fs::write(online.scene.path(".bashrc"), changed).unwrap();
    let options = shells(true, false);
    let source = Source::Channel(None);
    let installation = online.installation();
    let is_told = |text: &String| text.contains("bash was not set up");
    let plan = installation.plan_install(&source, &options).unwrap();
    assert!(plan.iter().any(is_told), "{plan:?}");
    let notes = installation.update(None, &options).unwrap().notes;
    assert!(notes.iter().any(is_told), "{notes:?}");
}

/// The help promises that later updates come from the releases.
#[test]
fn the_channel_changes_without_a_newer_version() {
    let online = installed(Channel::Main);
    let step = "take later updates from the channel stable";
    let notes = call(&online, Some(OLD), &Options::default(), &[step]).notes;
    assert!(
        notes[1].contains("come from the channel stable"),
        "{notes:?}"
    );
    assert_eq!(channel(&online), Some(Channel::Stable));
    online.build(&[NEW, OLD]);
    call(&online, None, &Options::default(), &[]);
    online.scene.assert_runs(OLD);

    let step = "take later updates from the channel main";
    online.build(&[OLD]);
    call(&online, None, &from(Channel::Main), &[step]);
    assert_eq!(channel(&online), Some(Channel::Main));
}

#[test]
fn damages_are_repaired_without_a_newer_version() {
    for channel in [Channel::Stable, Channel::Main] {
        let online = installed(channel);
        let scene = &online.scene;
        let damages: [&dyn Fn(); 5] = [
            &|| fs::remove_file(scene.active().join("cam-recorder")).unwrap(),
            &|| write_program(&scene.active().join("cam-recorder-viewer"), "#!/bin/sh\n"),
            &|| fs::remove_file(scene.active().join(MANIFEST)).unwrap(),
            &|| fs::remove_dir_all(scene.active()).unwrap(),
            &|| fs::remove_dir_all(scene.root().join("versions")).unwrap(),
        ];
        for damage in damages {
            damage();
            let found = online.installation().find_update(None, &Options::default());
            assert!(matches!(found, Ok(Update::Again { .. })), "{found:?}");
            let notes = call(&online, None, &Options::default(), &["again, because"]).notes;
            let is_told = |note: &String| note.contains("was installed again, because");
            assert!(notes.iter().any(is_told), "{notes:?}");
            // The files that nobody can name any more stay.
            for name in scene.versions() {
                if scene.active() != scene.root().join("versions").join(&name) {
                    fs::remove_dir_all(scene.root().join("versions").join(name)).unwrap();
                }
            }
        }
        // The command that is left still works.
        fs::remove_file(scene.path("bin/cam-recorder")).unwrap();
        let notes = call(&online, None, &Options::default(), &["create "]).notes;
        assert!(notes[1].contains("is there again"), "{notes:?}");
        // A newer version stays also if it is damaged.
        online.publish_newest("0.9.0");
        online.set_order(OLD, "0.9.0", "behind");
        if channel == Channel::Stable {
            damages[0]();
            call(
                &online,
                None,
                &Options::default(),
                &["install release 1.0.0"],
            );
            scene.assert_runs(OLD);
        }
    }
}

#[test]
fn cameras_are_added_to_a_version_that_is_newer_than_the_newest_release() {
    let online = with_cameras();
    online.publish_newest(NEW);
    set_good_source(&online, NEW);
    let installation = online.installation();
    let stable = from(Channel::Stable);
    installation.install_from_channel(None, &stable).unwrap();
    // As after a release that was withdrawn.
    online.publish_newest(OLD);
    let wanted = Options {
        cameras: Cameras::Build,
        ..Options::default()
    };
    let steps = ["install release 1.1.0", "build the camera", "remember that"];
    call(&online, None, &wanted, &steps);
    online.scene.assert_runs(NEW);
    assert!(sdk_of_active(&online).is_some());

    // An installation that says so but has none is not in order.
    let without = Options {
        cameras: Cameras::No,
        ..Options::default()
    };
    call(
        &online,
        None,
        &without,
        &["again, because it has a camera", "no cameras"],
    );
    assert_eq!(sdk_of_active(&online), None);
    let settings = online.scene.root().join("settings.json");
    let text = fs::read_to_string(&settings).unwrap();
    fs::write(
        &settings,
        text.replace("\"cameras\": false", "\"cameras\": true"),
    )
    .unwrap();
    let plan = installation.plan_repair().unwrap();
    assert!(plan[0].contains("it has no camera program"), "{plan:?}");
    installation.repair().unwrap();
    assert!(sdk_of_active(&online).is_some());
}

#[test]
fn another_camera_program_is_used_without_a_newer_version() {
    let online = with_cameras();
    online.publish_newest(OLD);
    set_good_source(&online, OLD);
    let installation = online.installation();
    let options = cameras(Channel::Stable);
    installation.install_from_channel(None, &options).unwrap();
    let builds = || {
        let log = fs::read_to_string(online.scene.path("cargo.log")).unwrap();
        log.lines().count()
    };
    call(&online, None, &options, &[]);

    // Only who asks for it gets the newer one, because the old one still works.
    let new = add_sdk(&online, "5.12.0");
    call(&online, None, &Options::default(), &[]);
    let step = "was built with SDK 5.11.10 and not with 5.12.0";
    call(&online, None, &options, &[step, "build the camera"]);
    assert_eq!(sdk_of_active(&online).as_deref(), Some("5.12.0"));
    assert_eq!(builds(), 2);

    let given = |sdk| Options {
        cameras: Cameras::Ready(online.scene.camera_program(OLD, sdk)),
        ..Options::default()
    };
    call(
        &online,
        None,
        &given("5.11.11"),
        &["does not have the camera program"],
    );
    assert_eq!(sdk_of_active(&online).as_deref(), Some("5.11.11"));
    assert_eq!(builds(), 2);

    // Whoever names an SDK wants that one, also after a repair.
    let computer = Computer {
        sdk: Some(new),
        ..online.computer()
    };
    let named = Scene::with_computer(computer, Arc::new(|_, _| Ok(())));
    let plan = named.plan_repair().unwrap();
    assert!(
        plan[0].contains("SDK 5.11.11 and not with 5.12.0"),
        "{plan:?}"
    );
    named.repair().unwrap();
    assert_eq!(sdk_of_active(&online).as_deref(), Some("5.12.0"));

    // An intact one is not built again only because another file is damaged.
    fs::remove_file(online.scene.active().join("cam-recorder")).unwrap();
    call(&online, None, &options, &["again, because"]);
    assert_eq!(builds(), 3);
}

#[test]
fn a_newer_version_stays_until_an_older_one_is_named() {
    let online = Online::new();
    let installation = online.installation();
    online.publish_newest(OLD);
    online.build(&[NEW, OLD]);
    let main = from(Channel::Main);
    installation.install_from_channel(None, &main).unwrap();
    let step = "take later updates from the channel stable";
    let notes = call(
        &online,
        None,
        &from(Channel::Stable),
        &[step, "install nothing"],
    )
    .notes;
    assert!(notes[0].contains("older than the installed"), "{notes:?}");
    assert!(notes[0].contains("--version"), "{notes:?}");
    online.scene.assert_runs(NEW);
    // There is no release of it, so it is loaded from where it came.
    fs::remove_file(online.scene.active().join("cam-recorder")).unwrap();
    installation.repair().unwrap();
    online.scene.assert_runs(NEW);

    let source = Source::Channel(Some(OLD.to_owned()));
    let plan = installation.plan_install(&source, &Options::default());
    let plan = plan.unwrap();
    assert!(
        plan[1].contains("go on, although release 1.0.0"),
        "{plan:?}"
    );
    let change = installation.update(Some(OLD.to_owned()), &Options::default());
    let notes = change.unwrap().notes;
    let is_told = |note: &&String| note.contains("which it replaces");
    assert_eq!(notes.iter().filter(is_told).count(), 1, "{notes:?}");
    online.scene.assert_runs(OLD);

    // The same with files.
    let new = online.scene.release(NEW);
    let notes = installation
        .install(&new, &Options::default())
        .unwrap()
        .notes;
    assert!(!notes.iter().any(|note| is_told(&note)), "{notes:?}");
    let old = online.scene.release(OLD);
    let plan = installation.plan_install(&Source::File(old.clone()), &Options::default());
    assert!(plan.unwrap()[0].contains("go on, although version 1.0.0"));
    let notes = installation
        .install(&old, &Options::default())
        .unwrap()
        .notes;
    assert_eq!(notes.iter().filter(is_told).count(), 1, "{notes:?}");
}

/// Only the commits tell which of two builds with the same number is newer.
#[test]
fn a_loaded_build_replaces_no_newer_one() {
    let online = installed(Channel::Main);
    let installation = online.installation();
    let loaded = online.scene.release(NEW);
    let default = Options::default();
    let source = Source::Loaded(loaded.clone());
    online.set_order(OLD, NEW, "behind");
    let plan = installation.plan_install(&source, &default).unwrap();
    assert!(plan[0].contains("change nothing"), "{plan:?}");
    installation.install_loaded(&loaded, &default).unwrap();
    online.scene.assert_runs(OLD);
    assert_eq!(channel(&online), Some(Channel::Main));

    online.set_order(OLD, NEW, "ahead");
    let plan = installation.plan_install(&source, &default).unwrap();
    assert!(plan[0].contains("install commit"), "{plan:?}");
    installation.install_loaded(&loaded, &default).unwrap();
    online.scene.assert_runs(NEW);
    let active = online.scene.active();
    fs::remove_file(active.join("cam-recorder")).unwrap();
    installation.install_loaded(&loaded, &default).unwrap();
    online.scene.assert_runs(NEW);
}
