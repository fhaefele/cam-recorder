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
use rustix::fs::{Access, access};
use tar::{Archive, EntryType};

use crate::{
    Error,
    computer::Computer,
    github::GitHub,
    manifest::{CAMERA_PROGRAM, Manifest, SDK_FILES},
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
    /// Honor an explicit directory even when it is unusable. Otherwise take
    /// the newest complete SDK with a supported version in its directory name.
    pub(crate) fn find(computer: &Computer) -> Option<Self> {
        if let Some(directory) = &computer.sdk {
            let sdk = Self::in_directory(directory)?;
            if let Some(version) = &sdk.version {
                supported_version(version)?;
            }
            return Some(sdk);
        }
        fs::read_dir(&computer.sdk_parent)
            .ok()?
            .filter_map(|entry| {
                let sdk = Self::in_directory(&entry.ok()?.path())?;
                Some((supported_version(sdk.version.as_deref()?)?, sdk))
            })
            .max_by_key(|(version, _)| *version)
            .map(|(_, sdk)| sdk)
    }

    fn in_directory(directory: &Path) -> Option<Self> {
        if !directory.is_absolute() {
            return None;
        }
        let real = directory.canonicalize().ok()?;
        // A helper built without the bank reader cannot verify front outputs.
        let reader = real.join("bin/impl/gpioTool");
        if !SDK_FILES
            .split_ascii_whitespace()
            .all(|file| real.join(file).is_file())
            || access(&reader, Access::EXEC_OK).is_err()
        {
            return None;
        }
        // Prefer the version behind a symlink, including when it is too old.
        // Preserve the name of a versioned link to an unversioned directory
        // because the camera program also records it at build time.
        fn suffix(path: &Path) -> Option<&[u8]> {
            path.file_name()?
                .as_encoded_bytes()
                .strip_prefix(SDK_NAME.as_bytes())
                .filter(|suffix| !suffix.is_empty())
        }
        let directory = if suffix(&real).is_none() && suffix(directory).is_some() {
            directory.to_owned()
        } else {
            real
        };
        let version = suffix(&directory).map(|name| String::from_utf8_lossy(name).into_owned());
        Some(Self { version, directory })
    }

    pub(crate) fn missing(computer: &Computer) -> String {
        match &computer.sdk {
            Some(path) => format!(
                "BASLER_FG_SDK_DIR must name the absolute path to a complete Framegrabber SDK 5.11.10 or later. Check {}",
                path.display()
            ),
            None => format!(
                "no complete Framegrabber SDK 5.11.10 or later found in {}. Install it or set BASLER_FG_SDK_DIR to its absolute path",
                computer.sdk_parent.display()
            ),
        }
    }
}

/// The optional fourth number is the vendor build. An omitted build sorts as zero.
/// The hexadecimal revision after a build does not affect the order.
fn supported_version(version: &str) -> Option<[u32; 4]> {
    let mut parts = version.split('.');
    let component = |part: &str| {
        if !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        part.parse::<u32>().ok()
    };
    let major = component(parts.next()?)?;
    let minor = component(parts.next()?)?;
    let patch = component(parts.next()?)?;
    let build = parts.next().unwrap_or("0");
    let build = match build.split_once('-') {
        Some((_, revision))
            if revision.is_empty() || !revision.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            return None;
        }
        Some((number, _)) => number,
        None => build,
    };
    let numbers = [major, minor, patch, component(build)?];
    (parts.next().is_none() && numbers >= [5, 11, 10, 0]).then_some(numbers)
}

/// Custom directories have no build-time version. The camera helper checks
/// the loaded library at runtime. Historical versions remain readable.
pub(crate) fn incompatible(version: &str) -> Option<String> {
    (version != "unknown" && supported_version(version).is_none()).then(|| {
        format!(
            "the camera program reports SDK {version} and needs Framegrabber SDK 5.11.10 or later"
        )
    })
}

/// Builds the camera program for the recorder of this manifest and returns its
/// path in `work`, a directory where nobody else can write.
pub(crate) fn build(
    computer: &Computer,
    github: &GitHub<'_>,
    manifest: &Manifest,
    work: &Path,
) -> Result<PathBuf, Error> {
    let sdk = Sdk::find(computer).ok_or_else(|| failed(Sdk::missing(computer)))?;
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
            "cargo ended with {status}. Read the build errors above. If the C compiler, \
             linker or libclang is missing, install the development packages \
             (on Ubuntu, build-essential and libclang-dev). For a custom libclang, \
             set LIBCLANG_PATH to the directory containing its shared library"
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
