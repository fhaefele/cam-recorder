//! What a release or an installed version consists of.

use std::{
    collections::BTreeMap,
    env::consts::{ARCH, EXE_SUFFIX, OS},
    error::Error,
    fmt,
    fs::File,
    io::{self, Read},
    path::Path,
};

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error as _, MapAccess, Visitor},
};
use sha2::{Digest, Sha256};

/// The name of the manifest among the files that it describes.
pub const MANIFEST: &str = "manifest.json";

/// The program that uses the camera SDK. It is built on the computer with the
/// cameras and added there, so a release never contains it.
pub const CAMERA_PROGRAM: &str = "cam-recorder-framegrabber";

/// Files the installer looks for on the camera computer. Keep this one
/// complete list so archive checks can distinguish it from a library import.
/// The independent check in scripts/check-archive.sh recognizes the same list.
pub const SDK_FILES: &str = "include/basler_fg.h include/siso_genicam.h lib64/libfglib5.so lib64/libsiso_genicam.so bin/impl/gpioTool";

/// The licences of cam-recorder itself.
pub const OWN_LICENSES: [&str; 3] = ["LICENSE", "LICENSE-APACHE", "LICENSE-MIT"];

/// The licences of the packages of others in the programs, and those of the Rust
/// library.
pub const DEPENDENCY_LICENSES: &str = "LICENSE-DEPENDENCIES";
pub const RUST_LICENSES: &str = "LICENSE-RUST-LIBRARY.html";

const FORMAT: u32 = 1;

/// The files of one version with everything that has to fit together.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    format: u32,
    pub version: String,
    /// The full Git commit that all programs were built from.
    pub commit: String,
    /// `linux`, `macos` or `windows`.
    pub system: String,
    /// For example `x86_64`.
    pub architecture: String,
    /// Only in an installed version that can use cameras.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_program: Option<CameraProgram>,
    #[serde(deserialize_with = "files")]
    pub files: BTreeMap<String, FileRecord>,
}

/// Reads the files, each of which must be named once. A map alone would keep the
/// last of several records without a word.
fn files<'de, D: Deserializer<'de>>(source: D) -> Result<BTreeMap<String, FileRecord>, D::Error> {
    struct Files;

    impl<'de> Visitor<'de> for Files {
        type Value = BTreeMap<String, FileRecord>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("files with their checksums")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut source: A) -> Result<Self::Value, A::Error> {
            let mut files = BTreeMap::new();
            while let Some((name, record)) = source.next_entry::<String, _>()? {
                if files.contains_key(&name) {
                    return Err(A::Error::custom(format!("it names {name:?} twice")));
                }
                files.insert(name, record);
            }
            Ok(files)
        }
    }

    source.deserialize_map(Files)
}

/// What the file [`CAMERA_PROGRAM`] was built against.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraProgram {
    /// The version of the Framegrabber SDK.
    pub sdk: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileRecord {
    pub size: u64,
    /// 64 lower-case hexadecimal digits.
    pub sha256: String,
}

impl FileRecord {
    pub fn of(path: &Path) -> io::Result<Self> {
        Self::read(File::open(path)?)
    }

    pub fn of_bytes(content: &[u8]) -> Self {
        Self {
            size: content.len() as u64,
            sha256: sha256(content),
        }
    }

    pub fn read(source: impl Read) -> io::Result<Self> {
        let mut content = Measured::new(source);
        io::copy(&mut content, &mut io::sink())?;
        Ok(content.finish())
    }
}

/// Why a manifest cannot be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestError(String);

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{MANIFEST} {}", self.0)
    }
}

impl Error for ManifestError {}

impl Manifest {
    /// Describes files that were built on this kind of computer.
    pub fn new(
        version: &str,
        commit: &str,
        files: BTreeMap<String, FileRecord>,
    ) -> Result<Self, ManifestError> {
        let manifest = Self {
            format: FORMAT,
            version: version.to_owned(),
            commit: commit.to_owned(),
            system: OS.to_owned(),
            architecture: ARCH.to_owned(),
            camera_program: None,
            files,
        };
        manifest.check()?;
        Ok(manifest)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ManifestError> {
        #[derive(Deserialize)]
        struct Format {
            format: u32,
        }
        let unreadable = |error| ManifestError(format!("is damaged: {error}"));
        // The rest may look different in another format.
        let Format { format } = serde_json::from_slice(bytes).map_err(unreadable)?;
        if format != FORMAT {
            return Err(ManifestError(format!(
                "has format {format}, but this program only knows format {FORMAT}. Use the \
                 cam-recorder-install of the release itself"
            )));
        }
        let manifest: Self = serde_json::from_slice(bytes).map_err(unreadable)?;
        manifest.check()?;
        Ok(manifest)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes =
            serde_json::to_vec_pretty(self).expect("text and numbers can always be written");
        bytes.push(b'\n');
        bytes
    }

    fn check(&self) -> Result<(), ManifestError> {
        let refuse = |problem: String| Err(ManifestError(problem));
        if !is_version(&self.version) {
            return refuse(format!("has the unusable version {:?}", self.version));
        }
        if !matches!(self.commit.len(), 40 | 64) || !is_lower_hex(&self.commit) {
            return refuse(format!(
                "has {:?} instead of a full Git commit",
                self.commit
            ));
        }
        for (name, record) in &self.files {
            if name == MANIFEST || !is_release_name(name) {
                return refuse(format!(
                    "names the file {name:?}, which cannot be a part of cam-recorder"
                ));
            }
            if record.sha256.len() != 64 || !is_lower_hex(&record.sha256) {
                return refuse(format!("has no usable checksum for {name}"));
            }
        }
        if self.commands().next().is_none() {
            return refuse("names no command".to_owned());
        }
        if self.camera_program.is_some() != self.files.contains_key(CAMERA_PROGRAM) {
            return refuse(format!(
                "does not say which SDK {CAMERA_PROGRAM} was built against"
            ));
        }
        Ok(())
    }

    /// The names of the programs that an operator calls.
    pub fn commands(&self) -> impl Iterator<Item = &str> {
        self.files
            .keys()
            .map(String::as_str)
            .filter(|name| is_program(name) && *name != CAMERA_PROGRAM)
    }

    /// Whether programs for this computer are described.
    pub fn fits_this_computer(&self) -> bool {
        self.system == OS && self.architecture == ARCH
    }
}

/// Whether a release can have this version, which becomes a part of a path.
pub(crate) fn is_version(version: &str) -> bool {
    let is_usable = |c: char| c.is_ascii_alphanumeric() || ".+-".contains(c);
    version.len() <= 64
        && version.starts_with(|c: char| c.is_ascii_digit())
        && version.chars().all(is_usable)
}

/// Names a version after its manifest, and through the checksums in there after
/// all of its files. `bytes` are those of the manifest.
pub fn version_name(manifest: &Manifest, bytes: &[u8]) -> String {
    format!(
        "{}-{}-{}",
        manifest.version,
        &manifest.commit[..12],
        &sha256(bytes)[..12]
    )
}

/// Whether a file of this name can belong to a release. No recording, session
/// file or log has a name like this.
pub fn is_release_name(name: &str) -> bool {
    [MANIFEST, DEPENDENCY_LICENSES, RUST_LICENSES].contains(&name)
        || OWN_LICENSES.contains(&name)
        || is_program(name)
}

/// Whether a file of a release is a program.
pub fn is_program(name: &str) -> bool {
    let name = name.strip_suffix(EXE_SUFFIX).unwrap_or(name);
    name.strip_prefix("cam-recorder").is_some_and(|rest| {
        rest.len() <= 64
            && (rest.is_empty() || rest.starts_with('-'))
            && rest.chars().all(|c| c.is_ascii_lowercase() || c == '-')
    })
}

pub(crate) fn is_lower_hex(text: &str) -> bool {
    text.bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn sha256(bytes: &[u8]) -> String {
    hex(Sha256::digest(bytes).as_ref())
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Describes everything that is read through it.
pub struct Measured<R> {
    source: R,
    size: u64,
    digest: Sha256,
}

impl<R: Read> Measured<R> {
    pub fn new(source: R) -> Self {
        Self {
            source,
            size: 0,
            digest: Sha256::new(),
        }
    }

    pub fn finish(self) -> FileRecord {
        FileRecord {
            size: self.size,
            sha256: hex(self.digest.finalize().as_ref()),
        }
    }
}

impl<R: Read> Read for Measured<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.source.read(buffer)?;
        self.size += count as u64;
        self.digest.update(&buffer[..count]);
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> FileRecord {
        FileRecord {
            size: 3,
            sha256: sha256(b"abc"),
        }
    }

    fn manifest(names: &[&str]) -> Result<Manifest, ManifestError> {
        let files = names.iter().map(|name| ((*name).to_owned(), record()));
        Manifest::new("1.2.3", &"5".repeat(40), files.collect())
    }

    #[test]
    fn it_survives_writing_and_reading() {
        let written = manifest(&["cam-recorder", "cam-recorder-viewer", "LICENSE-MIT"]).unwrap();
        let read = Manifest::from_bytes(&written.to_bytes()).unwrap();
        assert_eq!(read, written);
        assert_eq!(
            read.commands().collect::<Vec<_>>(),
            ["cam-recorder", "cam-recorder-viewer"]
        );
        assert!(read.fits_this_computer());
    }

    #[test]
    fn only_files_of_a_release_can_be_named() {
        for name in [
            "../cam-recorder",
            "/cam-recorder",
            "cam-recorder/x",
            "cam-recorder.h5",
            "cam-recorder-session.toml",
            "cam-recorder-..",
            "ls",
            "LICENSE.h5",
            "LICENSE-NOTES",
            "",
            "manifest.json",
        ] {
            let error = manifest(&["cam-recorder", name]).unwrap_err();
            assert!(error.to_string().contains(&format!("{name:?}")), "{error}");
        }
    }

    #[test]
    fn another_format_is_named_even_if_everything_else_differs() {
        let error = Manifest::from_bytes(br#"{"format": 2, "parts": []}"#).unwrap_err();
        assert!(error.to_string().contains("format 2"), "{error}");
    }

    #[test]
    fn a_file_without_checksum_is_refused() {
        let mut manifest = manifest(&["cam-recorder"]).unwrap();
        manifest.files.get_mut("cam-recorder").unwrap().sha256 = String::new();
        let error = Manifest::from_bytes(&manifest.to_bytes()).unwrap_err();
        assert!(error.to_string().contains("no usable checksum"), "{error}");
    }

    #[test]
    fn a_camera_program_needs_its_sdk() {
        let error = manifest(&["cam-recorder", CAMERA_PROGRAM]).unwrap_err();
        assert!(error.to_string().contains("which SDK"), "{error}");
    }
}
