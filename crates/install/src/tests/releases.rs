//! Releases that cannot be used.

use std::{
    env::consts::{ARCH, OS},
    io::{Read, Write},
    time::Duration,
};

use flate2::read::GzDecoder;

use super::*;

/// Expects a refusal that names the problem and changes nothing.
fn assert_refused(scene: &Scene, release: &Path, options: &Options, problem: &str) -> Error {
    let error = scene
        .installation()
        .install(release, options)
        .expect_err(problem);
    assert!(error.to_string().contains(problem), "{error}");
    if scene.root().join("current").exists() {
        scene.assert_runs(OLD);
        assert_eq!(scene.versions().len(), 1, "{problem}");
    } else {
        assert!(!scene.path("bin/cam-recorder").exists());
        assert!(!scene.root().exists(), "{problem}");
    }
    error
}

/// An archive with any names, also those that the tar library refuses to write.
fn archive(scene: &Scene, entries: &[(&str, tar::EntryType, &[u8])]) -> PathBuf {
    let path = scene.path("release.tar.gz");
    let mut archive = tar::Builder::new(GzEncoder::new(
        fs::File::create(&path).unwrap(),
        Compression::fast(),
    ));
    for (name, kind, content) in entries {
        let mut header = tar::Header::new_gnu();
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        header.set_entry_type(*kind);
        header.set_mode(0o755);
        header.set_size(content.len() as u64);
        if kind.is_symlink() || kind.is_hard_link() {
            header.set_link_name("/etc/passwd").unwrap();
        }
        header.set_cksum();
        archive.append(&header, *content).unwrap();
    }
    archive.into_inner().unwrap().finish().unwrap();
    path
}

fn unpacked(archive: &[u8]) -> io::Result<Vec<u8>> {
    let mut content = Vec::new();
    GzDecoder::new(archive).read_to_end(&mut content)?;
    Ok(content)
}

const FILE: tar::EntryType = tar::EntryType::Regular;

fn parts(scene: &Scene) -> [Vec<u8>; 3] {
    let release = scene.release(NEW);
    [MANIFEST, "cam-recorder", "cam-recorder-viewer"]
        .map(|name| fs::read(release.join(name)).unwrap())
}

#[test]
fn an_archive_installs_the_same_as_its_directory() {
    let scene = Scene::new();
    let [manifest, recorder, viewer] = parts(&scene);
    let archive = archive(
        &scene,
        &[
            ("top/", tar::EntryType::Directory, b""),
            ("top/manifest.json", FILE, &manifest),
            ("top/cam-recorder", FILE, &recorder),
            ("top/cam-recorder-viewer", FILE, &viewer),
        ],
    );
    let installation = scene.installation();
    let from_archive = installation.install(&archive, &Options::default()).unwrap();
    scene.assert_runs(NEW);
    let from_directory = installation
        .install(&scene.release(NEW), &Options::default())
        .unwrap();
    assert_eq!(from_archive.active, from_directory.active);
    assert_eq!(scene.versions().len(), 1);
}

#[test]
fn an_archive_cannot_write_outside_or_add_files() {
    let scene = Scene::with_old();
    let [manifest, recorder, viewer] = parts(&scene);
    let link = tar::EntryType::Symlink;
    let hard_link = tar::EntryType::Link;
    for (name, kind, problem) in [
        ("../cam-recorder", FILE, "\"../cam-recorder\""),
        ("top/../cam-recorder", FILE, "\"top/../cam-recorder\""),
        ("/cam-recorder", FILE, "\"/cam-recorder\""),
        ("top/../../../bin/ls", FILE, "bin/ls"),
        ("top/cam-recorder", link, "not a file of a release"),
        ("top/cam-recorder", hard_link, "not a file of a release"),
        ("top/library.so", FILE, "has no checksum"),
        ("top/manifest.json", FILE, "has no checksum"),
        ("..", tar::EntryType::Directory, "not a file of a release"),
    ] {
        let content: &[u8] = if kind == FILE { b"evil" } else { b"" };
        let archive = archive(
            &scene,
            &[
                ("top/manifest.json", FILE, &manifest),
                (name, kind, content),
            ],
        );
        assert_refused(&scene, &archive, &Options::default(), problem);
    }
    let twice = archive(
        &scene,
        &[
            ("top/manifest.json", FILE, &manifest),
            ("top/cam-recorder", FILE, &recorder),
            ("top/cam-recorder", FILE, &recorder),
        ],
    );
    assert_refused(&scene, &twice, &Options::default(), "twice");
    let without_viewer = archive(
        &scene,
        &[
            ("top/manifest.json", FILE, &manifest),
            ("top/cam-recorder", FILE, &recorder),
        ],
    );
    let problem = "cam-recorder-viewer is missing";
    assert_refused(&scene, &without_viewer, &Options::default(), problem);
    let late = archive(
        &scene,
        &[
            ("top/cam-recorder-viewer", FILE, &viewer),
            ("top/manifest.json", FILE, &manifest),
        ],
    );
    assert_refused(&scene, &late, &Options::default(), "does not begin with");
}

/// The library that reads archives would first fetch the whole name, and that
/// can need more memory than the computer has.
#[test]
fn a_long_name_is_refused_without_reading_it() {
    let scene = Scene::with_old();
    let [manifest, ..] = parts(&scene);
    for kind in [
        tar::EntryType::GNULongName,
        tar::EntryType::GNULongLink,
        tar::EntryType::XHeader,
        tar::EntryType::XGlobalHeader,
    ] {
        let path = scene.path("release.tar.gz");
        let mut output = GzEncoder::new(fs::File::create(&path).unwrap(), Compression::fast());
        let header = |name: &str, kind, size| {
            let mut header = tar::Header::new_gnu();
            header.set_path(name).unwrap();
            header.set_entry_type(kind);
            header.set_size(size);
            header.set_cksum();
            header
        };
        let first = header("top/manifest.json", FILE, manifest.len() as u64);
        output.write_all(first.as_bytes()).unwrap();
        output.write_all(&manifest).unwrap();
        let rest = manifest.len().next_multiple_of(512) - manifest.len();
        output.write_all(&vec![0; rest]).unwrap();
        let long = header("top/long", kind, 3 << 30);
        output.write_all(long.as_bytes()).unwrap();
        // The archive ends here, so reading the name would fail differently.
        output.finish().unwrap();
        let problem = "not a file of a release";
        assert_refused(&scene, &path, &Options::default(), problem);
    }
}

/// Also finds damage in the manifest, which has no checksum in itself.
#[test]
fn a_damaged_or_incomplete_archive_is_refused_at_any_place() {
    let scene = Scene::with_old();
    let [manifest, recorder, viewer] = parts(&scene);
    let path = archive(
        &scene,
        &[
            ("top/manifest.json", FILE, &manifest),
            ("top/cam-recorder", FILE, &recorder),
            ("top/cam-recorder-viewer", FILE, &viewer),
        ],
    );
    let good = fs::read(&path).unwrap();
    // The first ten bytes describe the archive, for example its time.
    for at in (10..good.len()).step_by(7) {
        let mut damaged = good.clone();
        damaged[at] ^= 0x10;
        // Among many equal bytes, other compressed data can mean the same.
        if unpacked(&damaged).ok() != unpacked(&good).ok() {
            fs::write(&path, damaged).unwrap();
            // The checksum of the archive comes last. Until then, a changed letter
            // can look like a release for another system.
            assert_refused(&scene, &path, &Options::default(), "release");
        }
        fs::write(&path, &good[..at]).unwrap();
        assert_refused(&scene, &path, &Options::default(), "release.tar.gz");
    }
    fs::write(&path, good).unwrap();
    let options = Options::default();
    scene.installation().install(&path, &options).unwrap();
    scene.assert_runs(NEW);
}

#[test]
fn missing_and_wrong_checksums_are_refused() {
    let scene = Scene::with_old();
    let options = Options::default();
    let release = scene.release(NEW);
    let good = fs::read_to_string(release.join(MANIFEST)).unwrap();
    let digest = FileRecord::of(&release.join("cam-recorder"))
        .unwrap()
        .sha256;

    fs::write(release.join(MANIFEST), good.replace(&digest, "")).unwrap();
    assert_refused(&scene, &release, &options, "no usable checksum");
    fs::write(release.join(MANIFEST), good.replace(&digest, &sha256(b""))).unwrap();
    assert_refused(&scene, &release, &options, "does not have the checksum");
    fs::remove_file(release.join(MANIFEST)).unwrap();
    assert_refused(&scene, &release, &options, "manifest.json is missing");

    fs::write(release.join(MANIFEST), good).unwrap();
    fs::remove_file(release.join("cam-recorder")).unwrap();
    assert_refused(&scene, &release, &options, "cam-recorder is missing");
    symlink("/etc/passwd", release.join("cam-recorder")).unwrap();
    assert_refused(&scene, &release, &options, "not a regular file");
    let nowhere = scene.path("nowhere.tar.gz");
    assert_refused(&scene, &nowhere, &options, "cannot be read");
}

#[test]
fn a_release_for_another_computer_is_refused() {
    let scene = Scene::with_old();
    let options = Options::default();
    let release = scene.release(NEW);
    let mut manifest = write_manifest(&release, NEW, &["cam-recorder", "cam-recorder-viewer"]);
    manifest.architecture = "invented".to_owned();
    fs::write(release.join(MANIFEST), manifest.to_bytes()).unwrap();
    let error = assert_refused(&scene, &release, &options, "on invented");
    let this = format!("this computer needs {OS} on {ARCH}");
    assert!(error.to_string().contains(&this), "{error}");

    // The manifest is wrong, but the program is made for something else.
    let release = scene.release(NEW);
    write_program(
        &release.join("cam-recorder"),
        "\u{7f}ELF of another computer",
    );
    write_manifest(&release, NEW, &["cam-recorder", "cam-recorder-viewer"]);
    assert_refused(&scene, &release, &options, "does not start");
}

#[test]
fn a_program_that_fails_or_has_another_version_is_refused() {
    let scene = Scene::with_old();
    let options = Options::default();
    let other_commit = version_script("cam-recorder", NEW).replace(&commit(NEW), &commit(OLD));
    for (script, problem) in [
        ("#!/bin/sh\necho 'cam-recorder 9.9.9'\n", "instead of"),
        ("#!/bin/sh\necho broken\nexit 3\n", "printed \"broken\""),
        (&other_commit, &format!("from commit {}", commit(OLD))),
        (
            &format!("#!/bin/sh\necho 'cam-recorder {NEW}'\n"),
            "from commit unknown",
        ),
    ] {
        let release = scene.release(NEW);
        write_program(&release.join("cam-recorder"), script);
        write_manifest(&release, NEW, &["cam-recorder", "cam-recorder-viewer"]);
        assert_refused(&scene, &release, &options, problem);
    }
}

#[test]
fn a_warning_does_not_make_a_program_unusable() {
    let scene = Scene::new();
    let release = scene.release(NEW);
    let script = version_script("cam-recorder", NEW);
    let script = script.replace("\necho", "\necho 'a warning' >&2\necho");
    write_program(&release.join("cam-recorder"), &script);
    write_manifest(&release, NEW, &["cam-recorder", "cam-recorder-viewer"]);
    let options = Options::default();
    scene.installation().install(&release, &options).unwrap();
    scene.assert_runs(NEW);
}

#[test]
fn a_program_that_does_not_end_is_ended_with_all_that_it_started() {
    let scene = Scene::with_old();
    let started = scene.path("started");
    for end in ["exit", "wait"] {
        let release = scene.release(NEW);
        let script = format!(
            "#!/bin/sh\nsleep 600 &\necho $! >{}\necho 'cam-recorder {NEW}'\n{end}\n",
            started.display()
        );
        write_program(&release.join("cam-recorder"), &script);
        write_manifest(&release, NEW, &["cam-recorder", "cam-recorder-viewer"]);
        let options = Options::default();
        assert_refused(
            &scene,
            &release,
            &options,
            "did not print its version and end",
        );
        let process = fs::read_to_string(&started).unwrap();
        let running = Path::new("/proc").join(process.trim()).join("exe");
        for _ in 0..200 {
            if fs::read_link(&running).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(fs::read_link(&running).is_err(), "{end}: it still runs");
    }
}

#[test]
fn a_camera_program_must_fit_the_recorder() {
    let scene = Scene::with_old();
    let release = scene.release(NEW);
    let with = |path: PathBuf| Options {
        cameras: Cameras::Ready(path),
        ..Options::default()
    };
    let refuse = |options: &Options, problem: &str| {
        assert_refused(&scene, &release, options, problem);
    };
    refuse(
        &with(scene.camera_program(OLD, "5.11.10")),
        "it has version 1.0.0",
    );
    refuse(
        &with(scene.camera_program(NEW, "")),
        "without the Framegrabber SDK",
    );
    for sdk in ["5.11.9.99", "5.11.10-rc1"] {
        refuse(&with(scene.camera_program(NEW, sdk)), "5.11.10 or later");
    }
    refuse(
        &with(release.join("cam-recorder")),
        "it is not cam-recorder-framegrabber",
    );
    refuse(&with(scene.path("nowhere")), "cannot be read");
    let other = scene.camera_program(NEW, "5.12.0");
    let script = fs::read_to_string(&other).unwrap();
    write_program(&other, script.replace(&commit(NEW), &commit("other")));
    refuse(&with(other), "it was built from commit");

    let viewer = scene.release_with("2.0.0", &["cam-recorder-viewer"]);
    let options = with(scene.camera_program("2.0.0", "5.11.10"));
    assert_refused(&scene, &viewer, &options, "has no cam-recorder");

    // Nobody may pass a camera program on.
    let mut manifest = write_manifest(&release, NEW, &["cam-recorder"]);
    let record = manifest.files["cam-recorder"].clone();
    manifest.files.insert(CAMERA_PROGRAM.to_owned(), record);
    let sdk = "5.11.10".to_owned();
    manifest.camera_program = Some(manifest::CameraProgram { sdk });
    fs::write(release.join(MANIFEST), manifest.to_bytes()).unwrap();
    refuse(&Options::default(), "must be built on the computer");
}

/// The original works, but not its copy in the installation.
#[test]
fn a_camera_program_that_needs_files_beside_it_is_refused() {
    let scene = Scene::with_old();
    let program = scene.camera_program(NEW, "5.11.10");
    let script = fs::read_to_string(&program).unwrap();
    let needs = "#!/bin/sh\n. \"$(dirname \"$0\")/beside\" || exit 1\n";
    write_program(&program, script.replacen("#!/bin/sh\n", needs, 1));
    fs::write(program.with_file_name("beside"), "").unwrap();
    let options = Options {
        cameras: Cameras::Ready(program),
        ..Options::default()
    };
    let release = scene.release(NEW);
    assert_refused(&scene, &release, &options, "it works there, but not from");
    assert_eq!(scene.versions().len(), 1);
}

#[test]
fn an_archive_has_one_directory_without_content() {
    let scene = Scene::with_old();
    let [manifest, recorder, viewer] = parts(&scene);
    let refused = |directories: &[&[u8]]| {
        let mut entries: Vec<_> = directories
            .iter()
            .map(|content| ("top/", tar::EntryType::Directory, *content))
            .collect();
        entries.extend([
            ("top/manifest.json", FILE, &manifest[..]),
            ("top/cam-recorder", FILE, &recorder),
            ("top/cam-recorder-viewer", FILE, &viewer),
        ]);
        for later in [false, true] {
            if later {
                let last = entries.remove(0);
                entries.push(last);
            }
            let path = archive(&scene, &entries);
            let problem = "\"top/\", which is not a file of a release";
            assert_refused(&scene, &path, &Options::default(), problem);
        }
    };
    refused(&[b"", b""]);
    refused(&[b"extra"]);
}

/// The installed manifest is written in another form than that of the release.
#[test]
fn a_manifest_that_could_not_be_read_again_is_not_written() {
    let scene = Scene::new();
    let record = FileRecord {
        size: 40,
        sha256: "a".repeat(64),
    };
    let letters = 'a'..='z';
    let names = letters.clone().flat_map(|first| {
        let letters = letters.clone();
        letters.clone().flat_map(move |second| {
            let third = letters.clone();
            third.map(move |third| format!("cam-recorder-{first}{second}{third}"))
        })
    });
    let files = names
        .take(8000)
        .map(|name| (name, record.clone()))
        .collect();
    let manifest = Manifest::new(NEW, &commit(NEW), files).unwrap();
    let compact = serde_json::to_vec(&manifest).unwrap();
    assert!(compact.len() < 1 << 20 && manifest.to_bytes().len() > 1 << 20);
    let manifest = Manifest::from_bytes(&compact).unwrap();
    let disk = Disk::default();
    let versions = crate::versions::Versions {
        root: scene.root(),
        disk: &disk,
    };
    let error = versions.stage(&manifest).unwrap_err();
    assert!(error.to_string().contains("too long"), "{error}");
    assert!(!scene.root().exists());
}

/// Each of them would install the right files, but not only those were sent.
#[test]
fn an_archive_with_anything_more_is_refused() {
    let scene = Scene::with_old();
    let [manifest, recorder, viewer] = parts(&scene);
    let with = |manifest: &[u8], recorder_name: &str| {
        archive(
            &scene,
            &[
                ("top/manifest.json", FILE, manifest),
                (recorder_name, FILE, &recorder),
                ("top/cam-recorder-viewer", FILE, &viewer),
            ],
        )
    };
    let refused = |path: &Path, problem| {
        assert_refused(&scene, path, &Options::default(), problem);
    };
    refused(
        &with(&manifest, "other/cam-recorder"),
        "\"other/cam-recorder\", which is not a file of a release",
    );

    let mut long = manifest.clone();
    long.resize(1 << 20, b' ');
    let good = with(&long, "top/cam-recorder");
    assert!(crate::release::Release::open(&good).is_ok());
    long.push(b'!');
    refused(
        &with(&long, "top/cam-recorder"),
        "manifest.json is too long",
    );
    let directory = scene.release(NEW);
    fs::write(directory.join(MANIFEST), &long).unwrap();
    refused(&directory, "manifest.json is too long");

    let text = String::from_utf8(manifest.clone()).unwrap();
    for (name, member) in [
        (
            "cam-recorder",
            r#""files": {"cam-recorder": {"size": 1, "sha256": ""},"#,
        ),
        ("files", r#""files": {}, "files": {"#),
    ] {
        let twice = text.replacen(r#""files": {"#, member, 1);
        assert_ne!(twice, text);
        refused(&with(twice.as_bytes(), "top/cam-recorder"), name);
    }

    let path = with(&manifest, "top/cam-recorder");
    let good = fs::read(&path).unwrap();
    for rest in [&good[..], b"!", &[0; 512]] {
        fs::write(&path, [&good, rest].concat()).unwrap();
        refused(&path, "goes on after its last file");
    }
    let end = 1024;
    for (rest, is_good) in [
        (vec![0; 10 * end], true),
        (vec![0; 2 << 20], false),
        ([vec![0; end], b"!".to_vec()].concat(), false),
    ] {
        let mut output = GzEncoder::new(fs::File::create(&path).unwrap(), Compression::fast());
        output.write_all(&unpacked(&good).unwrap()).unwrap();
        output.write_all(&rest).unwrap();
        output.finish().unwrap();
        if is_good {
            assert!(crate::release::Release::open(&path).is_ok());
        } else {
            refused(&path, "goes on after its last file");
        }
    }
}

/// An old version can still be wanted when the new one turns out to be unusable.
#[test]
fn an_unusable_release_removes_nothing() {
    let scene = Scene::with_old();
    let installation = scene.installation();
    let lock = crate::running::lock_version(&scene.active()).unwrap();
    installation
        .install(&scene.release(NEW), &Options::default())
        .unwrap();
    drop(lock);
    let before = scene.versions();
    assert_eq!(before.len(), 2);

    let wrong_checksum = scene.release("1.2.0");
    fs::write(wrong_checksum.join("cam-recorder-viewer"), "").unwrap();
    let fails = scene.release("1.3.0");
    write_program(&fails.join("cam-recorder"), "#!/bin/sh\nexit 1\n");
    write_manifest(&fails, "1.3.0", &["cam-recorder", "cam-recorder-viewer"]);
    let without_viewer = scene.release_with("1.4.0", &["cam-recorder"]);
    let missing = scene.path("missing");
    for release in [missing, wrong_checksum, fails, without_viewer] {
        installation
            .install(&release, &Options::default())
            .unwrap_err();
        assert_eq!(scene.versions(), before, "{}", release.display());
        scene.assert_runs(NEW);
    }
    installation
        .install(&scene.release("1.5.0"), &Options::default())
        .unwrap();
    assert_eq!(scene.versions().len(), 1);
}
