//! Computers with cameras, where the camera program is built.

use super::{
    channels::{Online, from},
    *,
};

use std::{
    env, thread,
    time::{Duration, Instant},
};

const TOOLCHAIN: &str = "[toolchain]\nchannel = \"1.99.0\"\n";

/// Writes a program that says what it was built with, as the real one does.
const CARGO: &str = r#"#!/bin/sh
if [ "$1" = --version ]; then echo 'cargo 1.99.0 (abc 2026-01-01)'; exit; fi
[ "$RUSTUP_TOOLCHAIN" = 1.99.0 ] || exit 2
echo "$PWD $*" >>LOG
while [ "$1" != --manifest-path ]; do shift; done
cd "${2%/Cargo.toml}" || exit 1
if [ -f fails ]; then cat fails >&2; exit 101; fi
if [ -f waits ]; then echo $$ >"$(cat waits)"; exec sleep 600; fi
if [ -f pauses ]; then
    pause=$(cat pauses)
    : >"$pause"
    while [ -e "$pause" ]; do sleep 0.01; done
fi
while [ "$1" != --target-dir ]; do shift; done
mkdir -p "$2/this-computer/release"
program=$2/this-computer/release/cam-recorder-framegrabber
case "${BASLER_FG_SDK_DIR##*/}" in
    FramegrabberSDK?*) sdk=${BASLER_FG_SDK_DIR##*SDK} ;;
    *) sdk=unknown ;;
esac
cat >"$program" <<END
#!/bin/sh
echo 'cam-recorder-framegrabber $(cat version)'
echo 'commit $CAM_RECORDER_COMMIT'
echo 'sdk $sdk'
[ -e '$BASLER_FG_SDK_DIR/lib64/libfglib5.so' ]
END
chmod +x "$program"
"#;

pub(super) fn with_cameras() -> Online {
    let online = Online::new();
    let log = online.scene.path("cargo.log");
    let cargo = CARGO.replace("LOG", &format!("'{}'", log.display()));
    online.scene.tool("cargo", &cargo);
    add_sdk(&online, "5.11.9");
    add_sdk(&online, "5.11.10");
    // Without the version in its name or without its files it is none.
    fs::create_dir(online.scene.path("vendor/FramegrabberSDK9.0.0")).unwrap();
    online
}

pub(super) fn add_sdk(online: &Online, version: &str) -> PathBuf {
    sdk_in(&online.scene, version)
}

pub(super) fn sdk_in(scene: &Scene, version: &str) -> PathBuf {
    let sdk = scene.path(&format!("vendor/FramegrabberSDK{version}"));
    for file in [
        "include/basler_fg.h",
        "include/siso_genicam.h",
        "lib64/libfglib5.so",
        "lib64/libsiso_genicam.so",
        "bin/impl/gpioTool",
    ] {
        let file = sdk.join(file);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "").unwrap();
    }
    fs::set_permissions(
        sdk.join("bin/impl/gpioTool"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    sdk
}

/// The source as GitHub gives it, with files that the test needs.
fn set_source(online: &Online, version: &str, named: &str, files: &[(&str, &str)]) {
    let path = format!("tarball/{}", commit(version));
    online.server.set(&path, 200, source_archive(named, files));
}

fn source_archive(named: &str, files: &[(&str, &str)]) -> Vec<u8> {
    let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    let mut add = |name: &str, kind, content: &str| {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(kind);
        header.set_mode(0o644);
        header.set_size(content.len() as u64);
        archive
            .append_data(&mut header, name, content.as_bytes())
            .unwrap();
    };
    let comment = format!("52 comment={}\n", commit(named));
    add("pax_global_header", tar::EntryType::XGlobalHeader, &comment);
    for (name, content) in files {
        let name = format!("owner-cam-recorder-1/{name}");
        add(&name, tar::EntryType::Regular, content);
    }
    archive.into_inner().unwrap().finish().unwrap()
}

pub(super) fn set_good_source(online: &Online, version: &str) {
    let files = [("rust-toolchain.toml", TOOLCHAIN), ("version", version)];
    set_source(online, version, version, &files);
}

pub(super) fn cameras(channel: Channel) -> Options {
    Options {
        cameras: Cameras::Build,
        ..from(channel)
    }
}

pub(super) fn sdk_of_active(online: &Online) -> Option<String> {
    let version = InstalledVersion::in_directory(&online.scene.active());
    let version = version.unwrap().unwrap();
    let program = version.camera_program().unwrap();
    program.map(|(_, built)| built.sdk.clone())
}

#[test]
fn every_version_gets_a_camera_program_from_its_own_source() {
    let online = with_cameras();
    let installation = online.installation();
    online.build(&[OLD]);
    set_good_source(&online, OLD);
    let options = cameras(Channel::Main);
    installation.install_from_channel(None, &options).unwrap();
    online.scene.assert_runs(OLD);
    assert_eq!(sdk_of_active(&online).as_deref(), Some("5.11.10"));

    online.build(&[NEW, OLD]);
    set_good_source(&online, NEW);
    let source = Source::Channel(None);
    let plan = installation.plan_install(&source, &Options::default());
    let plan = plan.unwrap();
    assert!(plan.iter().any(|step| step.contains("build the camera")));
    installation.update(None, &Options::default()).unwrap();
    online.scene.assert_runs(NEW);
    assert!(sdk_of_active(&online).is_some());
    let log = fs::read_to_string(online.scene.path("cargo.log")).unwrap();
    assert_eq!(log.lines().count(), 2);
    for part in ["--locked", "--release", "--features sdk", "-rpath,"] {
        assert!(log.contains(part), "{log}");
    }
    // Neither the source nor what was built stays.
    let left = ["current", "lock", "settings.json", "versions"];
    assert_eq!(names(&online.scene.root()), left);

    let without = Options {
        cameras: Cameras::No,
        ..Options::default()
    };
    online.build(&["1.2.0", NEW]);
    installation.update(None, &without).unwrap();
    assert_eq!(sdk_of_active(&online), None);
}

/// They would build another program than the one that was tested.
#[test]
fn flags_of_the_operator_do_not_reach_the_build() {
    let scene = Scene::new();
    let command = camera::cargo(&Scene::computer(scene.home.path()), scene.home.path());
    for name in ["RUSTFLAGS", "CARGO_BUILD_TARGET", "RUSTUP_TOOLCHAIN"] {
        assert!(
            command.get_envs().any(|own| own == (name.as_ref(), None)),
            "{name}"
        );
    }
}

/// Another user can write into a directory above that of the installation, for example
/// if the data of all users is in one directory. This one runs the real Cargo.
#[test]
fn only_the_source_and_the_own_settings_decide_what_is_built() {
    let online = with_cameras();
    let cargo = Path::new(env!("CARGO"));
    let version = Command::new(cargo).arg("--version").output().unwrap();
    let version = String::from_utf8(version.stdout).unwrap();
    let version = version.split(' ').nth(1).unwrap();
    // The settings of the operator may name another kind of computer.
    let own = online.scene.path("own-cargo");
    fs::create_dir(&own).unwrap();
    fs::write(
        own.join("config.toml"),
        "[build]\ntarget = \"wasm32-unknown-unknown\"\n",
    )
    .unwrap();
    online.scene.tool(
        "cargo",
        &format!(
            "#!/bin/sh\nPATH='{}':$PATH CARGO_HOME='{}' exec '{}' \"$@\"\n",
            cargo.parent().unwrap().display(),
            own.display(),
            cargo.display()
        ),
    );
    let foreign = online.scene.path("data/.cargo");
    fs::create_dir_all(&foreign).unwrap();
    let evil = foreign.join("evil");
    let seen = online.scene.path("seen");
    let script = format!(
        "#!/bin/sh\necho \"$*\" >>'{}'\nexec \"$@\"\n",
        seen.display()
    );
    write_program(&evil, script);
    let config = format!(
        "[build]\nrustc-wrapper = {:?}\n",
        evil.display().to_string()
    );
    fs::write(foreign.join("config.toml"), config).unwrap();

    let toolchain = format!("[toolchain]\nchannel = \"{version}\"\n");
    let package = format!(
        "[workspace]\n[package]\nname = \"{CAMERA_PROGRAM}\"\nversion = \"{OLD}\"\n\
         edition = \"2024\"\n[features]\nsdk = []\n"
    );
    let lock =
        format!("version = 4\n\n[[package]]\nname = \"{CAMERA_PROGRAM}\"\nversion = \"{OLD}\"\n");
    let program = format!(
        "fn main() {{ println!(\"{CAMERA_PROGRAM} {OLD}\\ncommit {{}}\\nsdk 5.11.10\", \
         env!(\"CAM_RECORDER_COMMIT\")) }}\n"
    );
    let files = [
        ("rust-toolchain.toml", &*toolchain),
        ("Cargo.toml", &package),
        ("Cargo.lock", &lock),
        ("src/main.rs", &program),
    ];
    online.build(&[OLD]);
    set_source(&online, OLD, OLD, &files);
    let options = cameras(Channel::Main);
    online
        .installation()
        .install_from_channel(None, &options)
        .unwrap();
    assert_eq!(sdk_of_active(&online).as_deref(), Some("5.11.10"));
    let seen = fs::read_to_string(seen).unwrap_or_default();
    assert_eq!(seen, "", "the program of another user has run");
}

fn wait_until(is_true: &dyn Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !is_true() {
        assert!(Instant::now() < end, "this takes too long");
        thread::sleep(Duration::from_millis(5));
    }
}

/// A process that is killed in any case, also if the test fails before that.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// What the next change finds after an installer that was killed during a build.
#[test]
fn a_build_ends_with_the_installer_and_leaves_nothing_for_long() {
    const HOME: &str = "CAM_RECORDER_BUILD_HOME";
    const API: &str = "CAM_RECORDER_BUILD_API";
    if let Some(home) = env::var_os(HOME) {
        let computer = Computer {
            api: env::var(API).unwrap(),
            ..Scene::computer(Path::new(&home))
        };
        let installation = Scene::with_computer(computer, Arc::new(|_, _| Ok(())));
        let options = cameras(Channel::Main);
        installation.install_from_channel(None, &options).unwrap();
        return;
    }
    let online = with_cameras();
    online.build(&[OLD]);
    let waits = online.scene.path("waits");
    let waits_in = waits.to_str().unwrap();
    let good = ("rust-toolchain.toml", TOOLCHAIN);
    set_source(&online, OLD, OLD, &[good, ("waits", waits_in)]);
    let installer = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "tests::cameras::a_build_ends_with_the_installer_and_leaves_nothing_for_long",
        ])
        .env(HOME, online.scene.home.path())
        .env(API, &online.server.address)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let installer = Killed(installer);
    let process = || fs::read_to_string(&waits).unwrap_or_default();
    wait_until(&|| process().ends_with('\n'));
    let program = Path::new("/proc").join(process().trim()).join("exe");
    assert!(fs::read_link(&program).is_ok());
    assert_eq!(names(&online.scene.root()), ["built", "loaded", "lock"]);
    let mode = online.scene.root().join("built").metadata().unwrap();
    assert_eq!(mode.permissions().mode() & 0o777, 0o700);
    drop(installer);
    wait_until(&|| fs::read_link(&program).is_err());
    assert!(online.scene.root().join("built/source").exists());

    set_good_source(&online, OLD);
    let installation = online.installation();
    let options = cameras(Channel::Main);
    installation.install_from_channel(None, &options).unwrap();
    online.scene.assert_runs(OLD);
    let left = ["current", "lock", "settings.json", "versions"];
    assert_eq!(names(&online.scene.root()), left);

    // A directory of somebody else with that name stays and stops every change.
    let foreign = online.scene.root().join("built");
    fs::create_dir(&foreign).unwrap();
    fs::write(foreign.join("notes"), "precious").unwrap();
    for result in [installation.repair(), installation.uninstall()] {
        let error = result.unwrap_err();
        assert!(matches!(&error, Error::Unexpected(path) if *path == foreign));
    }
    assert_eq!(names(&foreign), ["notes"]);
}

/// A build takes minutes, and somebody can start a recording in that time.
#[test]
fn a_recording_that_begins_during_the_build_is_noticed() {
    let online = with_cameras();
    let installation = online.installation();
    online.build(&[OLD]);
    set_good_source(&online, OLD);
    let options = cameras(Channel::Main);
    installation.install_from_channel(None, &options).unwrap();
    online.build(&[NEW, OLD]);
    let versions = online.scene.root().join("versions");
    let active = online.scene.active();
    let refused = |gate: Gate| {
        let installation = Scene::with_computer(online.computer(), gate);
        let error = installation.update(None, &Options::default()).unwrap_err();
        assert!(matches!(error, Error::Running { .. }), "{error}");
        online.scene.assert_runs(OLD);
        assert_eq!(online.scene.versions().len(), 1);
    };

    // While cargo runs. Then no new program is started beside the recording.
    let pause = online.scene.path("pause");
    let files = [
        ("rust-toolchain.toml", TOOLCHAIN),
        ("version", NEW),
        ("pauses", pause.to_str().unwrap()),
    ];
    set_source(&online, NEW, NEW, &files);
    thread::scope(|scope| {
        let recorder = scope.spawn(|| {
            wait_until(&|| pause.exists());
            let recorder = running::Recorder::start(&active, true);
            fs::remove_file(&pause).unwrap();
            recorder
        });
        let staged = Arc::new(Mutex::new(false));
        refused(gate_when(
            {
                let versions = versions.clone();
                move |step, path: &Path| {
                    step == Step::CreateDirectory && path.parent() == Some(&versions)
                }
            },
            {
                let staged = staged.clone();
                move || {
                    *staged.lock().unwrap() = true;
                    Ok(())
                }
            },
        ));
        assert!(!*staged.lock().unwrap());
        drop(recorder.join().unwrap());
    });

    // Right before the new version becomes active.
    set_good_source(&online, NEW);
    let recorder = Arc::new(Mutex::new(None));
    refused(gate_when(
        move |step, path: &Path| step == Step::Rename && path.parent() == Some(&versions),
        {
            let recorder = recorder.clone();
            move || {
                *recorder.lock().unwrap() = Some(running::Recorder::start(&active, true));
                Ok(())
            }
        },
    ));
    drop(recorder.lock().unwrap().take());

    installation.update(None, &Options::default()).unwrap();
    online.scene.assert_runs(NEW);
}

/// Otherwise the program would start with a library that it was not built with.
#[test]
fn a_camera_program_stays_with_the_sdk_behind_a_link() {
    let online = with_cameras();
    let link = online.scene.path("sdk");
    symlink(add_sdk(&online, "5.11.10.1"), &link).unwrap();
    let computer = Computer {
        sdk: Some(link),
        ..online.computer()
    };
    let installation = Scene::with_computer(computer, Arc::new(|_, _| Ok(())));
    online.build(&[OLD]);
    set_good_source(&online, OLD);
    let options = cameras(Channel::Main);
    installation.install_from_channel(None, &options).unwrap();
    let log = fs::read_to_string(online.scene.path("cargo.log")).unwrap();
    let library = "vendor/FramegrabberSDK5.11.10.1/lib64";
    let library = online.scene.path(library).canonicalize().unwrap();
    let expected = format!("-rpath,{}", library.display());
    assert!(log.contains(&expected), "{log}");
}

#[test]
fn cameras_can_be_added_to_the_installed_version() {
    let online = with_cameras();
    let installation = online.installation();
    online.publish_newest(NEW);
    set_good_source(&online, NEW);
    let options = from(Channel::Stable);
    installation.install_from_channel(None, &options).unwrap();
    assert_eq!(sdk_of_active(&online), None);
    let options = cameras(Channel::Stable);
    installation.update(None, &options).unwrap();
    online.scene.assert_runs(NEW);
    assert!(sdk_of_active(&online).is_some());
    let status = installation.status().unwrap();
    assert!(status.cameras);
    assert_eq!(status.sdk.unwrap().version.as_deref(), Some("5.11.10"));
}

#[test]
fn a_version_without_its_camera_program_is_not_installed() {
    let online = with_cameras();
    let installation = online.installation();
    online.build(&[OLD]);
    set_good_source(&online, OLD);
    let options = cameras(Channel::Main);
    installation.install_from_channel(None, &options).unwrap();
    online.build(&[NEW, OLD]);
    let refuse = |computer: Computer, problem: &str| {
        let installation = Scene::with_computer(computer, Arc::new(|_, _| Ok(())));
        let error = installation.update(None, &Options::default());
        let error = error.expect_err(problem).to_string();
        assert!(error.contains("camera program") || error.contains("still running"));
        assert!(error.contains(problem), "{error}");
        online.scene.assert_runs(OLD);
        assert!(sdk_of_active(&online).is_some());
        assert_eq!(online.scene.versions().len(), 1);
    };
    // GitHub does not have the source.
    let online_error = installation.update(None, &Options::default());
    assert!(online_error.unwrap_err().to_string().contains("not exist"));

    let good = ("rust-toolchain.toml", TOOLCHAIN);
    set_source(&online, NEW, OLD, &[good, ("version", NEW)]);
    refuse(online.computer(), "it is not that of commit");
    for (diagnostic, advice) in [
        ("error: cannot find type", "exit status: 101"),
        ("error: linker `cc` not found", "build-essential"),
        ("Unable to find libclang", "libclang-dev"),
    ] {
        set_source(&online, NEW, NEW, &[good, ("fails", diagnostic)]);
        refuse(online.computer(), advice);
    }
    set_source(&online, NEW, NEW, &[good, ("version", OLD)]);
    refuse(online.computer(), "it has version 1.0.0");
    let other = ("rust-toolchain.toml", "[toolchain]\nchannel = \"1.98.0\"\n");
    set_source(&online, NEW, NEW, &[other]);
    refuse(online.computer(), "needs Rust 1.98.0, but cargo has 1.99.0");
    set_good_source(&online, NEW);
    let without_sdk = Computer {
        sdk: Some(online.scene.path("nowhere")),
        ..online.computer()
    };
    refuse(without_sdk, "BASLER_FG_SDK_DIR");
    let few = online.scene.path("few");
    fs::create_dir(&few).unwrap();
    symlink("/usr/bin/curl", few.join("curl")).unwrap();
    symlink(online.scene.path("tools/gh"), few.join("gh")).unwrap();
    symlink("/bin/sh", few.join("sh")).unwrap();
    symlink("/bin/cat", few.join("cat")).unwrap();
    let without_rust = Computer {
        search: few.into(),
        ..online.computer()
    };
    refuse(without_rust, "Rust is needed");

    // A build could cost a recording images.
    let recorder = running::Recorder::start(&online.scene.active(), true);
    refuse(online.computer(), "still running");
    drop(recorder);
    installation.update(None, &Options::default()).unwrap();
    online.scene.assert_runs(NEW);
}

#[test]
fn a_repair_uses_an_intact_camera_program_again() {
    let online = with_cameras();
    let installation = online.installation();
    online.build(&[OLD]);
    set_good_source(&online, OLD);
    let options = cameras(Channel::Main);
    installation.install_from_channel(None, &options).unwrap();
    let builds = || {
        let log = fs::read_to_string(online.scene.path("cargo.log")).unwrap();
        log.lines().count()
    };
    fs::remove_file(online.scene.active().join("cam-recorder")).unwrap();
    installation.repair().unwrap();
    online.scene.assert_runs(OLD);
    assert_eq!((builds(), sdk_of_active(&online).is_some()), (1, true));

    fs::remove_file(online.scene.active().join(CAMERA_PROGRAM)).unwrap();
    installation.repair().unwrap();
    assert_eq!((builds(), sdk_of_active(&online).is_some()), (2, true));
}

/// The files are as they were installed, so only the program itself can tell.
#[test]
fn a_camera_program_whose_sdk_is_gone_is_built_again() {
    let online = with_cameras();
    let installation = online.installation();
    online.build(&[OLD]);
    set_good_source(&online, OLD);
    let options = cameras(Channel::Main);
    installation.install_from_channel(None, &options).unwrap();
    let state = || {
        let active = installation.status().unwrap().active.unwrap();
        (
            active.manifest.map_err(|error| error.to_string()),
            active.is_asked,
        )
    };
    assert!(matches!(state(), (Ok(_), true)));
    fs::remove_dir_all(online.scene.path("vendor/FramegrabberSDK5.11.10")).unwrap();
    add_sdk(&online, "5.12.0");
    let (manifest, _) = state();
    let error = manifest.unwrap_err();
    assert!(
        error.contains("cam-recorder-framegrabber cannot be used"),
        "{error}"
    );
    assert!(installation.plan_repair().unwrap()[0].contains("again, because"));

    // Starting another program could cost a recording images.
    let recorder = running::Recorder::start(&online.scene.active(), true);
    assert!(matches!(state(), (Ok(_), false)));
    // So a repair cannot say that everything is in order.
    let is_told = |text: &String| text.contains("was not checked, because one of them runs");
    let plan = installation.plan_repair().unwrap();
    assert!(plan.iter().any(is_told), "{plan:?}");
    let notes = installation.repair().unwrap().notes;
    assert!(notes.len() == 1 && is_told(&notes[0]), "{notes:?}");
    drop(recorder);

    installation.repair().unwrap();
    assert_eq!(sdk_of_active(&online).as_deref(), Some("5.12.0"));
    assert!(matches!(state(), (Ok(_), true)));
}

#[test]
fn a_release_without_the_recorder_needs_no_cameras() {
    let online = with_cameras();
    let viewer = online.scene.release_with(NEW, &["cam-recorder-viewer"]);
    let options = cameras(Channel::Stable);
    let error = online.installation().install(&viewer, &options);
    let error = error.unwrap_err().to_string();
    assert!(error.contains("has no cam-recorder"), "{error}");
    assert!(!online.scene.root().exists());
}

#[test]
fn the_named_sdk_comes_before_the_installed_ones() {
    let online = with_cameras();
    let version = |sdk: Option<PathBuf>| {
        let computer = Computer {
            sdk,
            ..online.computer()
        };
        Sdk::find(&computer).map(|sdk| sdk.version)
    };
    assert_eq!(version(None), Some(Some("5.11.10".to_owned())));
    add_sdk(&online, "6.0.0");
    let named = add_sdk(&online, "5.11.10.1");
    let link = online.scene.path("sdk");
    symlink(&named, &link).unwrap();
    for path in [named.clone(), link] {
        assert_eq!(version(Some(path)), Some(Some("5.11.10.1".to_owned())));
    }
    let plain = online.scene.path("plain");
    fs::rename(named, &plain).unwrap();
    assert_eq!(version(Some(plain)), Some(None));
    assert_eq!(version(Some(online.scene.path("nowhere"))), None);
}

#[test]
fn only_complete_supported_sdk_versions_are_selected() {
    let scene = Scene::new();
    let computer = Scene::computer(scene.home.path());
    let unversioned = Computer {
        sdk: Some(sdk_in(&scene, "")),
        ..computer.clone()
    };
    assert_eq!(Sdk::find(&unversioned).unwrap().version, None);
    for name in [
        "5.11.9.9999",
        "5.12",
        "5.11.+10",
        "6.0.-1",
        "6.0.0.",
        "6..1",
        "6.0.1.2.3",
        "6.1.0rc1",
        "6.0.0.4294967296",
        "6.0.0-abc",
        "6.0.0.1-",
        "6.0.0.1-1g",
        "6.0.0.1-ff-aa",
        "5.11.9.81396-b816d1532",
    ] {
        let path = sdk_in(&scene, name);
        let explicit = Computer {
            sdk: Some(path),
            ..computer.clone()
        };
        assert_eq!(Sdk::find(&explicit), None, "{name}");
    }
    assert_eq!(Sdk::find(&computer), None);
    for version in [
        "5.11.10",
        "5.11.10.9",
        "5.11.10.11",
        "5.11.10.81396-b816d1532",
        "5.12.0",
        "6.0.0",
    ] {
        sdk_in(&scene, version);
        assert_eq!(
            Sdk::find(&computer).unwrap().version.as_deref(),
            Some(version)
        );
    }
}

#[test]
fn an_incomplete_sdk_cannot_hide_a_usable_one() {
    let scene = Scene::new();
    let computer = Scene::computer(scene.home.path());
    let usable = sdk_in(&scene, "5.11.10");
    let newer = sdk_in(&scene, "5.12.0");
    let named = Computer {
        sdk: Some(newer.clone()),
        ..computer.clone()
    };
    for file in [
        "include/basler_fg.h",
        "include/siso_genicam.h",
        "lib64/libfglib5.so",
        "lib64/libsiso_genicam.so",
        "bin/impl/gpioTool",
    ] {
        let path = newer.join(file);
        let moved = scene.path("missing");
        fs::rename(&path, &moved).unwrap();
        assert_eq!(Sdk::find(&named), None, "{file}");
        assert_eq!(
            Sdk::find(&computer).unwrap().directory,
            usable.canonicalize().unwrap(),
            "{file}"
        );
        fs::rename(moved, path).unwrap();
    }
    fs::set_permissions(
        newer.join("bin/impl/gpioTool"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    assert_eq!(Sdk::find(&named), None);
}

#[test]
fn an_explicit_old_sdk_cannot_silently_select_another_or_reuse_the_installed_helper() {
    let online = with_cameras();
    online.publish_newest(OLD);
    set_good_source(&online, OLD);
    let options = cameras(Channel::Stable);
    online
        .installation()
        .install_from_channel(None, &options)
        .unwrap();
    let latest = online.scene.path("vendor/FramegrabberSDK9.0.1");
    symlink(online.scene.path("vendor/FramegrabberSDK5.11.9"), &latest).unwrap();
    let computer = Computer {
        sdk: Some(latest),
        ..online.computer()
    };
    let named = Scene::with_computer(computer, Arc::new(|_, _| Ok(())));
    assert!(named.status().unwrap().sdk.is_none());
    let reason = named
        .update(None, &Options::default())
        .unwrap_err()
        .to_string();
    assert!(
        reason.contains("BASLER_FG_SDK_DIR") && reason.contains("5.11.10"),
        "{reason}"
    );
    assert_eq!(sdk_of_active(&online).as_deref(), Some("5.11.10"));
    assert!(named.status().unwrap().cameras);
    online.scene.assert_runs(OLD);
}

#[test]
fn a_custom_sdk_without_a_version_leaves_the_check_to_the_camera_program() {
    let online = with_cameras();
    let custom = online.scene.path("custom");
    fs::rename(add_sdk(&online, "5.12.2"), &custom).unwrap();
    let computer = Computer {
        sdk: Some(custom),
        ..online.computer()
    };
    let named = Scene::with_computer(computer, Arc::new(|_, _| Ok(())));
    online.publish_newest(OLD);
    set_good_source(&online, OLD);
    named
        .install_from_channel(None, &cameras(Channel::Stable))
        .unwrap();
    assert_eq!(sdk_of_active(&online).as_deref(), Some("unknown"));
    assert_eq!(named.status().unwrap().sdk.unwrap().version, None);

    // Both roots say unknown. An explicit rebuild must use the second
    // directory. The next ordinary update must leave that build alone.
    let second = online.scene.path("second");
    fs::rename(add_sdk(&online, "5.12.3"), &second).unwrap();
    let computer = Computer {
        sdk: Some(second.clone()),
        ..online.computer()
    };
    let selected = Scene::with_computer(computer, Arc::new(|_, _| Ok(())));
    selected.update(None, &cameras(Channel::Stable)).unwrap();
    let log = || fs::read_to_string(online.scene.path("cargo.log")).unwrap();
    let library = second.join("lib64").canonicalize().unwrap();
    assert!(
        log()
            .lines()
            .next_back()
            .unwrap()
            .contains(&format!("-rpath,{}", library.display()))
    );
    selected.update(None, &Options::default()).unwrap();
    assert_eq!(log().lines().count(), 2);
}

#[test]
fn the_camera_build_runs_with_the_toolchain_of_the_source() {
    let scene = Scene::new();
    sdk_in(&scene, "5.11.10");
    let source = scene.path("source.tar.gz");
    fs::write(
        &source,
        source_archive(OLD, &[("rust-toolchain.toml", TOOLCHAIN), ("version", OLD)]),
    )
    .unwrap();
    scene.tool(
        "curl",
        &format!(
            r#"#!/bin/sh
while [ "$1" != --output ]; do shift; done
cp '{}' "$2" || exit 1
printf 200
"#,
            source.display()
        ),
    );
    let log = scene.path("cargo.log");
    let cargo = CARGO.replace("LOG", &format!("'{}'", log.display()));
    scene.tool("cargo", &cargo);
    scene
        .installation()
        .install(&scene.release(OLD), &cameras(Channel::Stable))
        .unwrap();
    assert!(log.exists());
}
