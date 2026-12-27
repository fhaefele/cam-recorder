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
    process,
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
        // A link can lead to another SDK later, and the program must stay with the one
        // that it was built with. The camera program finds out its version in the same
        // way, from the name of the directory that it is built with.
        let directory = directory
            .canonicalize()
            .ok()
            .filter(|real| version(real).is_some())
            .unwrap_or_else(|| directory.to_owned());
        is_complete.then(|| Self {
            version: version(&directory),
            directory,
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
/// path in `work`, a directory where nobody else can write.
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
    let toolchain = check_toolchain(computer, &source)?;
    let target = work.join("target");
    let mut build = cargo(computer, Path::new("/"));
    build
        // It does not find the file with the toolchain from there.
        .env("RUSTUP_TOOLCHAIN", toolchain)
        .args([
            "rustc",
            "--locked",
            "--release",
            "--package",
            CAMERA_PROGRAM,
        ])
        .args(["--bin", CAMERA_PROGRAM, "--features", "sdk"])
        .arg("--manifest-path")
        .arg(source.join("Cargo.toml"))
        // Not another kind of computer, which the settings of the operator can name.
        .args(["--target", "host-tuple", "--target-dir"])
        .arg(&target)
        // Then the program finds the libraries, and these find each other,
        // whatever the environment is when the recorder starts it.
        .args(["--", "-C"])
        .arg(format!(
            "link-arg=-Wl,--disable-new-dtags,-rpath,{}",
            real(&sdk.directory.join("lib64")).display()
        ))
        .env("BASLER_FG_SDK_DIR", &sdk.directory)
        .env("CAM_RECORDER_COMMIT", &manifest.commit);
    let status = process::run_visibly(&mut build)
        .map_err(not_started)?
        .status;
    if status.success() {
        find_built(&target)
    } else {
        Err(failed(format!(
            "cargo ended with {status}. Its messages above say why"
        )))
    }
}

fn real(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_owned())
}

/// The program in the directory for the kind of this computer, whose name only Cargo
/// knows.
fn find_built(target: &Path) -> Result<PathBuf, Error> {
    let entries = fs::read_dir(target).map_err(|error| Error::disk("read", target, error))?;
    entries
        .filter_map(|entry| Some(entry.ok()?.path().join("release").join(CAMERA_PROGRAM)))
        .find(|path| path.is_file())
        .ok_or_else(|| failed("cargo did not say where it put the program"))
}

fn not_started(error: std::io::Error) -> Error {
    failed(format!("cargo does not start: {error}"))
}

/// Cargo with nothing from the environment that would change the result. What it
/// prints goes to the operator, because a build takes minutes.
///
/// It also reads settings in all directories above `place`.
pub(crate) fn cargo(computer: &Computer, place: &Path) -> Command {
    let mut command = computer.command("nice");
    command
        .args(["-n", "19", "cargo"])
        .current_dir(place)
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
/// a distribution does not. Returns the name of the toolchain.
fn check_toolchain(computer: &Computer, source: &Path) -> Result<String, Error> {
    let path = source.join("rust-toolchain.toml");
    let text = fs::read_to_string(&path).map_err(|error| Error::disk("read", &path, error))?;
    let wanted = text
        .lines()
        .find_map(|line| line.strip_prefix("channel")?.trim().strip_prefix('='))
        .map(|value| value.trim().trim_matches('"'))
        .ok_or_else(|| failed("its source does not name a toolchain"))?;
    // Installs the toolchain if it is missing, which can take a while. For that it has
    // to run where the file is. It runs nothing that the settings there name.
    let mut question = cargo(computer, source);
    question.arg("--version").stdout(Stdio::piped());
    let answer = process::run_visibly(&mut question).map_err(not_started)?;
    let answer = String::from_utf8_lossy(&answer.stdout);
    let found = answer.split(' ').nth(1).unwrap_or("none").trim();
    if found == wanted {
        Ok(wanted.to_owned())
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
