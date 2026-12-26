//! Releases that cannot be used.

use std::{
    env::consts::{ARCH, OS},
    io::Read,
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
    assert!(!scene.root().join("staging").exists(), "{problem}");
    if scene.root().join("current").exists() {
        scene.assert_runs(OLD);
        assert_eq!(scene.versions().len(), 1, "{problem}");
    } else {
        assert!(!scene.path("bin/cam-recorder").exists());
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
            assert_refused(&scene, &path, &Options::default(), "release.tar.gz");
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
    for (script, problem) in [
        ("#!/bin/sh\necho 'cam-recorder 9.9.9'\n", "instead of"),
        ("#!/bin/sh\necho broken\nexit 3\n", "printed \"broken\""),
    ] {
        let release = scene.release(NEW);
        write_program(&release.join("cam-recorder"), script);
        write_manifest(&release, NEW, &["cam-recorder", "cam-recorder-viewer"]);
        assert_refused(&scene, &release, &options, problem);
    }
}

#[test]
fn a_camera_program_must_fit_the_recorder() {
    let scene = Scene::with_old();
    let release = scene.release(NEW);
    let with = |path: PathBuf| Options {
        camera_program: Some(path),
        ..Options::default()
    };
    let refuse = |options: &Options, problem: &str| {
        assert_refused(&scene, &release, options, problem);
    };
    refuse(
        &with(scene.camera_program(OLD, "5.11")),
        "it has version 1.0.0",
    );
    refuse(
        &with(scene.camera_program(NEW, "")),
        "without the Framegrabber SDK",
    );
    refuse(
        &with(release.join("cam-recorder")),
        "it is not cam-recorder-framegrabber",
    );
    refuse(&with(scene.path("nowhere")), "cannot be read");
    let other = scene.camera_program(NEW, "5.12");
    let script = fs::read_to_string(&other).unwrap();
    write_program(&other, &script.replace(&commit(NEW), &commit("other")));
    refuse(&with(other), "it was built from commit");

    let viewer = scene.release_with("2.0.0", &["cam-recorder-viewer"]);
    let options = with(scene.camera_program("2.0.0", "5.11"));
    assert_refused(&scene, &viewer, &options, "has no cam-recorder");

    // Nobody may pass a camera program on.
    let mut manifest = write_manifest(&release, NEW, &["cam-recorder"]);
    let record = manifest.files["cam-recorder"].clone();
    manifest.files.insert(CAMERA_PROGRAM.to_owned(), record);
    let sdk = "5.11".to_owned();
    manifest.camera_program = Some(manifest::CameraProgram { sdk });
    fs::write(release.join(MANIFEST), manifest.to_bytes()).unwrap();
    refuse(&Options::default(), "must be built on the computer");
}
