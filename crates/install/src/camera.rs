//! Building the camera program on the computer with the cameras.
//!
//! The SDK of the vendor must not be passed on, so no release contains a program
//! that was built with it. It is built here, from the source of exactly the commit
//! that the recorder comes from, with the toolchain and the dependencies that this
//! commit names. If a finished program can be had one day, it takes the place of
//! [`build`], as [`crate::Cameras::Ready`] does already.

use std::{
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use flate2::read::GzDecoder;
use tar::{Archive, EntryType};

use crate::{
    Error,
    computer::Computer,
    github::GitHub,
    manifest::{CAMERA_PROGRAM, Manifest},
};

const SDK_NAME: &str = "FramegrabberSDK";

/// The Framegrabber SDK of the vendor on this computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sdk {
    pub directory: PathBuf,
    /// From the name of its directory, because it says it nowhere else.
    pub version: Option<String>,
}

impl Sdk {
    /// The one that `BASLER_FG_SDK_DIR` names, or the newest installed one.
    pub(crate) fn find(computer: &Computer) -> Option<Self> {
        if let Some(directory) = &computer.sdk {
            return Self::in_directory(directory);
        }
        fs::read_dir(&computer.sdk_parent)
            .ok()?
            .filter_map(|entry| Self::in_directory(&entry.ok()?.path()))
            .filter(|sdk| sdk.version.is_some())
            .max_by_key(|sdk| numbers(sdk.version.as_deref().unwrap_or_default()))
    }

    fn in_directory(directory: &Path) -> Option<Self> {
        let is_complete =
            directory.join("include/basler_fg.h").is_file() && directory.join("lib64").is_dir();
        let version = |path: &Path| {
            let name = path.file_name()?.to_str()?;
            let version = name.strip_prefix(SDK_NAME)?;
            (!version.is_empty()).then(|| version.to_owned())
        };
        is_complete.then(|| Self {
            directory: directory.to_owned(),
            version: version(directory).or_else(|| version(&directory.canonicalize().ok()?)),
        })
    }
}

/// So that 5.11 comes after 5.9.
fn numbers(version: &str) -> Vec<u64> {
    version
        .split('.')
        .map(|part| part.parse().unwrap_or(0))
        .collect()
}

/// Builds the camera program for the recorder of this manifest and returns its
/// path in `work`, an empty directory.
pub(crate) fn build(
    computer: &Computer,
    github: &GitHub<'_>,
    manifest: &Manifest,
    work: &Path,
) -> Result<PathBuf, Error> {
    let sdk = Sdk::find(computer).ok_or_else(|| {
        failed(format!(
            "the Framegrabber SDK is in neither {} nor the directory that BASLER_FG_SDK_DIR \
             names. Install it from the website of the vendor",
            computer.sdk_parent.display()
        ))
    })?;
    if !computer.has_program("cargo") {
        return Err(failed(
            "Rust is needed to build it. Install it from https://rustup.rs",
        ));
    }
    let archive = work.join("source.tar.gz");
    github.load_source(&manifest.commit, &archive)?;
    let source = unpack(&archive, &manifest.commit, &work.join("source"))?;
    check_toolchain(computer, &source)?;
    let target = work.join("target");
    let status = cargo(computer, &source)
        .args([
            "rustc",
            "--locked",
            "--release",
            "--package",
            CAMERA_PROGRAM,
        ])
        .args(["--bin", CAMERA_PROGRAM, "--features", "sdk"])
        .arg("--target-dir")
        .arg(&target)
        // Then the program finds the libraries, and these find each other,
        // whatever the environment is when the recorder starts it.
        .args(["--", "-C"])
        .arg(format!(
            "link-arg=-Wl,--disable-new-dtags,-rpath,{}",
            sdk.directory.join("lib64").display()
        ))
        .env("BASLER_FG_SDK_DIR", &sdk.directory)
        .env("CAM_RECORDER_COMMIT", &manifest.commit)
        .status()
        .map_err(|error| failed(format!("cargo does not start: {error}")))?;
    if status.success() {
        Ok(target.join("release").join(CAMERA_PROGRAM))
    } else {
        Err(failed(format!(
            "cargo ended with {status}. Its messages above say why"
        )))
    }
}

/// Cargo with nothing from the environment that would change the result. What it
/// prints goes to the operator, because a build takes minutes.
pub(crate) fn cargo(computer: &Computer, source: &Path) -> Command {
    let mut command = computer.command("nice");
    command
        .args(["-n", "19", "cargo"])
        .current_dir(source)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    for name in [
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_BUILD_TARGET",
        "CARGO_BUILD_RUSTFLAGS",
        "RUSTC",
        "RUSTUP_TOOLCHAIN",
    ] {
        command.env_remove(name);
    }
    command
}

/// Refuses a Cargo that does not follow the file with the toolchain, as one from
/// a distribution does not.
fn check_toolchain(computer: &Computer, source: &Path) -> Result<(), Error> {
    let path = source.join("rust-toolchain.toml");
    let text = fs::read_to_string(&path).map_err(|error| Error::disk("read", &path, error))?;
    let wanted = text
        .lines()
        .find_map(|line| line.strip_prefix("channel")?.trim().strip_prefix('='))
        .map(|value| value.trim().trim_matches('"'))
        .ok_or_else(|| failed("its source does not name a toolchain"))?;
    // Installs the toolchain if it is missing, which can take a while.
    let answer = cargo(computer, source)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| failed(format!("cargo does not start: {error}")))?;
    let answer = String::from_utf8_lossy(&answer.stdout);
    let found = answer.split(' ').nth(1).unwrap_or("none").trim();
    if found == wanted {
        Ok(())
    } else {
        Err(failed(format!(
            "it needs Rust {wanted}, but cargo has {found}. Install Rust from https://rustup.rs, \
             which brings the right version by itself"
        )))
    }
}

/// Unpacks the source of a commit and returns its directory.
fn unpack(archive: &Path, commit: &str, directory: &Path) -> Result<PathBuf, Error> {
    let unusable = |problem: String| failed(format!("its source cannot be used: {problem}"));
    let unreadable = |error: std::io::Error| unusable(error.to_string());
    let open = || {
        File::open(archive)
            .map(|file| Archive::new(GzDecoder::new(file)))
            .map_err(|error| Error::disk("open", archive, error))
    };
    // Git writes the name of the commit into every archive.
    let mut comment = String::new();
    let mut own = open()?;
    let first = own.entries().map_err(unreadable)?.raw(true).next();
    if let Some(entry) = first {
        let entry = entry.map_err(unreadable)?;
        if entry.header().entry_type() == EntryType::XGlobalHeader {
            entry
                .take(4096)
                .read_to_string(&mut comment)
                .map_err(unreadable)?;
        }
    }
    if !comment.contains(&format!(" comment={commit}\n")) {
        return Err(unusable(format!("it is not that of commit {commit}")));
    }
    open()?.unpack(directory).map_err(unreadable)?;
    let mut entries = fs::read_dir(directory).map_err(unreadable)?;
    match (entries.next(), entries.next()) {
        (Some(Ok(only)), None) => Ok(only.path()),
        _ => Err(unusable("it is not in one directory".to_owned())),
    }
}

fn failed(problem: impl Into<String>) -> Error {
    Error::CameraBuild(problem.into())
}
