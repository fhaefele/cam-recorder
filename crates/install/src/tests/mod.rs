use std::{
    collections::BTreeMap,
    fs, io,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
};

use flate2::{Compression, write::GzEncoder};
use tempfile::TempDir;

use crate::{
    computer::Computer,
    disk::{Disk, Gate, Step},
    manifest::{CAMERA_PROGRAM, FileRecord, MANIFEST, Manifest, sha256},
    *,
};

mod cameras;
mod changes;
mod channels;
mod facts;
mod interruptions;
mod lock;
mod owners;
mod releases;
mod requests;
mod running;
mod server;
mod shells;
#[path = "../../tests/support/write.rs"]
mod write;

use write::write_program;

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
        Self::with_computer(Self::computer(home), Arc::new(|_, _| Ok(())))
    }

    /// Nothing of the real computer but its programs, and no network.
    fn computer(home: &Path) -> Computer {
        let tools = home.join("tools");
        Computer {
            home: home.to_owned(),
            zsh: home.to_owned(),
            configuration: home.join("config"),
            search: format!("{}:/usr/bin:/bin", tools.display()).into(),
            sdk: None,
            sdk_parent: home.join("vendor"),
            api: "http://127.0.0.1:9".to_owned(),
        }
    }

    fn with_computer(computer: Computer, gate: Gate) -> Installation {
        let home = computer.home.clone();
        let (data, commands) = (home.join("data"), home.join("bin"));
        Installation::new(&data, &commands, computer, Disk::new(gate))
    }

    /// A program that the installer finds before the real one.
    fn tool(&self, name: &str, script: &str) {
        fs::create_dir_all(self.path("tools")).unwrap();
        write_program(&self.path("tools").join(name), script);
    }

    fn installation(&self) -> Installation {
        Self::at(self.home.path())
    }

    fn with_gate(home: &Path, gate: Gate) -> Installation {
        Self::with_computer(Self::computer(home), gate)
    }

    fn path(&self, path: &str) -> PathBuf {
        self.home.path().join(path)
    }

    fn root(&self) -> PathBuf {
        self.path("data/cam-recorder-install")
    }

    /// A release with the recorder and the viewer.
    fn release(&self, version: &str) -> PathBuf {
        self.release_with(version, &["cam-recorder", "cam-recorder-viewer"])
    }

    fn release_with(&self, version: &str, names: &[&str]) -> PathBuf {
        let directory = self.path(&format!("releases/{version}"));
        fs::create_dir_all(&directory).unwrap();
        for name in names {
            write_program(&directory.join(name), version_script(name, version));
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

    /// The first line that the operator gets from a command.
    fn runs(&self, name: &str) -> String {
        let mut command = Command::new(self.path("bin").join(name));
        command.arg("--version").stdout(Stdio::piped());
        let output = start(&mut command).wait_with_output().unwrap();
        let output = String::from_utf8(output.stdout).unwrap();
        output.lines().next().unwrap_or_default().to_owned()
    }

    fn assert_runs(&self, version: &str) {
        for name in ["cam-recorder", "cam-recorder-viewer"] {
            assert_eq!(self.runs(name), format!("{name} {version}"));
        }
    }

    /// The directory of the active version.
    fn active(&self) -> PathBuf {
        self.root().join("current").canonicalize().unwrap()
    }

    fn versions(&self) -> Vec<String> {
        names(&self.root().join("versions"))
    }
}

/// Starts a program that the installer has just written in this process, see
/// [`write_program`].
fn start(command: &mut Command) -> Child {
    loop {
        match command.spawn() {
            Ok(child) => return child,
            Err(error) if error.kind() == io::ErrorKind::ExecutableFileBusy => {}
            Err(error) => panic!("{command:?} does not start: {error}"),
        }
    }
}

fn version_script(name: &str, version: &str) -> String {
    let commit = commit(version);
    format!("#!/bin/sh\necho '{name} {version}'\necho 'commit {commit}'\n")
}

/// An invented commit for each version.
fn commit(version: &str) -> String {
    sha256(version.as_bytes())[..40].to_owned()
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

/// Lets a gate also do something at the first step that `is_it` accepts.
fn gate_when(
    is_it: impl Fn(Step, &Path) -> bool + Send + Sync + 'static,
    event: impl Fn() -> io::Result<()> + Send + Sync + 'static,
) -> Gate {
    let is_done = Mutex::new(false);
    Arc::new(move |step, path| {
        let mut is_done = is_done.lock().unwrap();
        if *is_done || !is_it(step, path) {
            return Ok(());
        }
        *is_done = true;
        event()
    })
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

fn stop_at(stop: impl Fn(Step, &Path) -> bool + Send + Sync + 'static) -> Gate {
    // From here no more writes are possible, as after a kill.
    let stopped = Mutex::new(false);
    Arc::new(move |step, path| {
        let mut stopped = stopped.lock().unwrap();
        *stopped |= stop(step, path);
        if *stopped {
            return Err(io::ErrorKind::StorageFull.into());
        }
        Ok(())
    })
}
