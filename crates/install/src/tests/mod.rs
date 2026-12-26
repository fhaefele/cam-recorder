use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
};

use flate2::{Compression, write::GzEncoder};
use tempfile::TempDir;

use crate::{
    disk::{Disk, Gate, Step},
    manifest::{CAMERA_PROGRAM, FileRecord, MANIFEST, Manifest, sha256},
    *,
};

mod changes;
mod interruptions;
mod owners;
mod releases;

const OLD: &str = "1.0.0";
const NEW: &str = "1.1.0";

/// A home directory with releases of invented programs.
struct Scene {
    home: TempDir,
}

impl Scene {
    fn new() -> Self {
        Self {
            home: tempfile::tempdir().unwrap(),
        }
    }

    /// With a first version that is installed.
    fn with_old() -> Self {
        let scene = Self::new();
        scene
            .installation()
            .install(&scene.release(OLD), &Options::default())
            .unwrap();
        scene
    }

    fn at(home: &Path) -> Installation {
        Installation::at(&home.join("data/cam-recorder"), &home.join("bin"))
    }

    fn installation(&self) -> Installation {
        Self::at(self.home.path())
    }

    fn with_gate(home: &Path, gate: Gate) -> Installation {
        Installation::with_disk(
            &home.join("data/cam-recorder"),
            &home.join("bin"),
            Disk::new(gate),
        )
    }

    fn path(&self, path: &str) -> PathBuf {
        self.home.path().join(path)
    }

    fn root(&self) -> PathBuf {
        self.path("data/cam-recorder")
    }

    /// A release with the recorder and the viewer.
    fn release(&self, version: &str) -> PathBuf {
        self.release_with(version, &["cam-recorder", "cam-recorder-viewer"])
    }

    fn release_with(&self, version: &str, names: &[&str]) -> PathBuf {
        let directory = self.path(&format!("releases/{version}"));
        fs::create_dir_all(&directory).unwrap();
        for name in names {
            write_program(&directory.join(name), &version_script(name, version));
        }
        write_manifest(&directory, version, names);
        directory
    }

    /// A program like the one that is built with the camera SDK.
    fn camera_program(&self, version: &str, sdk: &str) -> PathBuf {
        let path = self.path(&format!("built/{version}-{sdk}"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let script = format!(
            "#!/bin/sh\necho 'library of the vendor'\necho '{CAMERA_PROGRAM} {version}'\n\
             echo 'commit {}'\necho 'sdk {sdk}'\n",
            commit(version)
        );
        write_program(&path, &script);
        path
    }

    /// The Python recorder as uv installs it.
    fn python(&self) -> PathBuf {
        let tool = self.path("uv/tools/cam-recorder");
        fs::create_dir_all(tool.join("bin")).unwrap();
        fs::create_dir_all(self.path("bin")).unwrap();
        fs::write(tool.join("uv-receipt.toml"), "[tool]\n").unwrap();
        for name in ["cam-recorder", "cam-recorder-viewer"] {
            let program = tool.join("bin").join(name);
            write_program(&program, "#!/bin/sh\necho Python\n");
            symlink(&program, self.path("bin").join(name)).unwrap();
        }
        tool
    }

    /// What the operator gets from a command.
    fn runs(&self, name: &str) -> String {
        let output = Command::new(self.path("bin").join(name))
            .arg("--version")
            .output()
            .unwrap_or_else(|error| panic!("{name} does not start: {error}"));
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn assert_runs(&self, version: &str) {
        for name in ["cam-recorder", "cam-recorder-viewer"] {
            assert_eq!(self.runs(name), format!("{name} {version}"));
        }
    }

    fn versions(&self) -> Vec<String> {
        names(&self.root().join("versions"))
    }
}

fn version_script(name: &str, version: &str) -> String {
    format!("#!/bin/sh\necho '{name} {version}'\n")
}

/// An invented commit for each version.
fn commit(version: &str) -> String {
    sha256(version.as_bytes())[..40].to_owned()
}

fn write_program(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn write_manifest(directory: &Path, version: &str, names: &[&str]) -> Manifest {
    let files: BTreeMap<_, _> = names
        .iter()
        .map(|name| {
            let record = FileRecord::of(&directory.join(name)).unwrap();
            ((*name).to_owned(), record)
        })
        .collect();
    let manifest = Manifest::new(version, &commit(version), files).unwrap();
    fs::write(directory.join(MANIFEST), manifest.to_bytes()).unwrap();
    manifest
}

fn names(directory: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Runs `event` instead of the change with this number, counted from zero.
fn gate_at(number: usize, event: impl Fn() -> io::Result<()> + Send + Sync + 'static) -> Gate {
    let count = Mutex::new(0);
    Arc::new(move |_, _| {
        let mut count = count.lock().unwrap();
        *count += 1;
        if *count == number + 1 {
            event()
        } else {
            Ok(())
        }
    })
}
