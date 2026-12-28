//! Puts programs that were just built into the archive of a release.
//!
//! This is a tool for the build and is not installed. It refuses programs that
//! contain or need the camera SDK, which must not be passed on.
#![deny(clippy::print_stdout, clippy::print_stderr)]

mod licenses;

use std::{
    borrow::Cow,
    collections::BTreeMap,
    env::consts::{ARCH, EXE_SUFFIX, OS},
    error::Error,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

use cam_recorder_install::{
    manifest::{
        CAMERA_PROGRAM, FileRecord, MANIFEST, Manifest, OWN_LICENSES, SDK_FILES, is_program,
    },
    version::Printed,
};
use clap::Parser;
use flate2::{Compression, write::GzEncoder};

const APACHE_LICENSE: &str = include_str!("../../../../../LICENSE-APACHE");

/// In the order of [`OWN_LICENSES`].
const LICENSE_TEXTS: [&[u8]; 3] = [
    include_bytes!("../../../../../LICENSE"),
    APACHE_LICENSE.as_bytes(),
    include_bytes!("../../../../../LICENSE-MIT"),
];

/// Names of libraries of the Framegrabber SDK, in lower case. A program that uses
/// them has one of these or of [`VENDOR_FUNCTIONS`] in its table of libraries or
/// symbols, on every system. Windows does not care about the case of a file name.
const VENDOR_LIBRARIES: [&str; 2] = ["fglib5", "siso_genicam"];

/// Names of functions in those libraries. Their case matters, and other programs
/// have names like `cfg_init`.
const VENDOR_FUNCTIONS: [&str; 4] = [
    "Fg_Init",
    "Fg_FreeGrabber",
    "Fg_AcquireEx",
    "Fg_getLastErrorNumber",
];

/// Put programs into the archive of a release
///
/// Prints the path of the archive. The programs must be built from COMMIT for
/// this kind of computer, because each of them is asked for its version. Run this in
/// the repository, where the licence texts of all dependencies are looked for.
#[derive(Parser)]
#[command(name = "cam-recorder-package")]
struct Arguments {
    /// The full Git commit that the programs were built from
    #[arg(long)]
    commit: String,
    /// The directory for the archive
    #[arg(long, value_name = "DIRECTORY")]
    output: PathBuf,
    /// A directory of this computer whose path no program may contain
    #[arg(long, value_name = "DIRECTORY")]
    private: Vec<String>,
    /// The Rust target that the programs were built for [default: that of rustc]
    #[arg(long)]
    target: Option<String>,
    #[arg(required = true, value_name = "PROGRAM")]
    programs: Vec<PathBuf>,
}

fn main() -> ExitCode {
    let done = package(&Arguments::parse()).and_then(|archive| {
        writeln!(io::stdout(), "{}", archive.display())?;
        Ok(())
    });
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(io::stderr(), "cam-recorder-package: error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn package(arguments: &Arguments) -> Result<PathBuf, Box<dyn Error>> {
    let private: Vec<_> = arguments
        .private
        .iter()
        .map(|directory| {
            let canonical = fs::canonicalize(directory).ok();
            let canonical = canonical.as_deref().and_then(Path::to_str);
            let forms = forms_of(directory, canonical, cfg!(windows));
            (directory.as_str(), forms)
        })
        .collect();
    let mut contents = BTreeMap::new();
    let mut version = None;
    for path in &arguments.programs {
        let program = read_program(path, &arguments.commit, &private)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        if version.get_or_insert(program.version.clone()) != &program.version {
            return Err("the programs have different versions".into());
        }
        if contents
            .insert(program.name.clone(), program.content)
            .is_some()
        {
            return Err(format!("{} is given twice", program.name).into());
        }
    }
    let programs: Vec<_> = contents
        .keys()
        .map(|name| name.strip_suffix(EXE_SUFFIX).unwrap_or(name))
        .collect();
    let dependencies = licenses::collect(&programs, arguments.target.as_deref())?;
    let own = OWN_LICENSES
        .into_iter()
        .zip(LICENSE_TEXTS.map(<[u8]>::to_vec));
    for (name, text) in own.chain(dependencies) {
        contents.insert(name.to_owned(), text);
    }
    let records = contents
        .iter()
        .map(|(name, content)| (name.clone(), FileRecord::of_bytes(content)));
    let version = version.ok_or("there is no program")?;
    let manifest = Manifest::new(&version, &arguments.commit, records.collect())?;
    let product = if contents.contains_key("cam-recorder") {
        "cam-recorder"
    } else {
        "cam-recorder-viewer"
    };
    let name = format!(
        "{product}-{version}-{}-{OS}-{ARCH}",
        &arguments.commit[..12]
    );
    let archive = arguments.output.join(format!("{name}.tar.gz"));
    let file = File::create_new(&archive)
        .map_err(|error| format!("cannot create {}: {error}", archive.display()))?;
    write_archive(file, &name, &manifest, &contents).inspect_err(|_| {
        let _ = fs::remove_file(&archive);
    })?;
    Ok(archive)
}

struct Built {
    name: String,
    version: String,
    content: Vec<u8>,
}

fn read_program(
    path: &Path,
    commit: &str,
    private: &[(&str, Vec<String>)],
) -> Result<Built, Box<dyn Error>> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| is_program(name))
        .ok_or("this is not a program of cam-recorder")?;
    let content = fs::read(path)?;
    for text in texts_of(&content) {
        let library = || vendor_library(&text);
        if let Some(vendor) = find_any(&text, &VENDOR_FUNCTIONS).or_else(library) {
            return Err(
                format!("it uses the camera SDK ({vendor}), which must not be passed on").into(),
            );
        }
        let comparable = comparable(&text, cfg!(windows));
        for (directory, forms) in private {
            let forms: Vec<_> = forms.iter().map(String::as_str).collect();
            if find_any(&comparable, &forms).is_some() {
                return Err(format!("it contains the path {directory} of this computer").into());
            }
        }
    }
    let command = name.strip_suffix(EXE_SUFFIX).unwrap_or(name);
    if command == CAMERA_PROGRAM {
        return Err("the camera program is only built where it is used".into());
    }
    let output = Command::new(path.canonicalize()?)
        .arg("--version")
        .output()?;
    let text = String::from_utf8(output.stdout)?;
    let printed = Printed::read(&text, command)
        .filter(|_| output.status.success())
        .ok_or("it does not print its version")?;
    if printed.commit != Some(commit) {
        let found = printed.commit.unwrap_or("unknown");
        return Err(format!("it was built from commit {found} and not from {commit}").into());
    }
    Ok(Built {
        name: name.to_owned(),
        version: printed.version.to_owned(),
        content,
    })
}

/// What to search in a program: its bytes, and what they are as UTF-16, which
/// Windows uses for many names. Such a text can begin at an even or an odd byte.
fn texts_of(content: &[u8]) -> impl Iterator<Item = Cow<'_, [u8]>> {
    let utf_16 = [0, 1].into_iter().map(move |start| {
        let (units, _) = content.get(start..).unwrap_or_default().as_chunks();
        let units = units.iter().copied().map(u16::from_le_bytes);
        let text: String = char::decode_utf16(units)
            .map(|character| character.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
        Cow::Owned(text.into_bytes())
    });
    [Cow::Borrowed(content)].into_iter().chain(utf_16)
}

/// What a program contains if the path of a directory is in it, as [`comparable`]
/// gives it. The canonical path also has the long names of Windows where the given
/// one has short ones like `RUNNER~1`.
fn forms_of(directory: &str, canonical: Option<&str>, is_windows: bool) -> Vec<String> {
    let mut forms = Vec::new();
    for path in [Some(directory), canonical].into_iter().flatten() {
        // This prefix can also be missing in the program.
        let path = if is_windows {
            path.strip_prefix(r"\\?\").unwrap_or(path)
        } else {
            path
        };
        let path = comparable(path.as_bytes(), is_windows);
        let path = String::from_utf8_lossy(&path);
        let path = path.trim_end_matches('/');
        // The root of a disk says nothing about the computer.
        if path.contains('/') {
            // Something in the directory, or the directory itself.
            forms.extend([format!("{path}/"), format!("{path}\0")]);
        }
    }
    forms
}

/// Makes the different ways to write a path on Windows equal: both separators, also
/// mixed or doubled as in a quoted text, and upper and lower case.
fn comparable(content: &[u8], is_windows: bool) -> Vec<u8> {
    if !is_windows {
        return content.to_owned();
    }
    let mut comparable = Vec::with_capacity(content.len());
    for byte in content {
        let byte = match byte {
            b'\\' => b'/',
            byte => byte.to_ascii_lowercase(),
        };
        if byte != b'/' || comparable.last() != Some(&b'/') {
            comparable.push(byte);
        }
    }
    comparable
}

/// The installer contains one list of paths to check on the target. An
/// actual import is a separate name. Never exempt a whole program or line.
fn vendor_library(text: &[u8]) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    let name = find_any(&lower, &VENDOR_LIBRARIES)?;
    let Some(start) = text
        .windows(SDK_FILES.len())
        .position(|s| s == SDK_FILES.as_bytes())
    else {
        return Some(name);
    };
    find_any(&lower[..start], &VENDOR_LIBRARIES)
        .or_else(|| find_any(&lower[start + SDK_FILES.len()..], &VENDOR_LIBRARIES))
}

fn find_any<'n>(content: &[u8], names: &[&'n str]) -> Option<&'n str> {
    // Few bytes begin a name, and only there the names are compared.
    let begins = |byte: u8| names.iter().any(|name| name.as_bytes()[0] == byte);
    let is_first: [bool; 256] = std::array::from_fn(|byte| begins(byte as u8));
    (0..content.len())
        .filter(|&at| is_first[usize::from(content[at])])
        .find_map(|at| {
            let rest = &content[at..];
            names
                .iter()
                .copied()
                .find(|name| rest.starts_with(name.as_bytes()))
        })
}

/// Writes the manifest first, because the installer needs it for the rest.
fn write_archive(
    file: File,
    directory: &str,
    manifest: &Manifest,
    contents: &BTreeMap<String, Vec<u8>>,
) -> io::Result<()> {
    let mut archive = tar::Builder::new(GzEncoder::new(file, Compression::default()));
    let mut add = |name: &str, content: &[u8]| {
        // Without times and users, so that equal programs give equal archives.
        let mut header = tar::Header::new_gnu();
        header.set_mode(if is_program(name) { 0o755 } else { 0o644 });
        header.set_size(content.len() as u64);
        header.set_mtime(0);
        // Fails for a long name. The installer refuses what tar does with those.
        header.set_path(format!("{directory}/{name}"))?;
        header.set_cksum();
        archive.append(&header, content)
    };
    add(MANIFEST, &manifest.to_bytes())?;
    for (name, content) in contents {
        add(name, content)?;
    }
    archive.into_inner()?.finish()?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_installer_file_list_is_exempt() {
        assert_eq!(vendor_library(SDK_FILES.as_bytes()), None);
        for text in [
            format!("libfglib5.so\0{SDK_FILES}"),
            format!("{SDK_FILES}libsiso_genicam.so\0"),
            SDK_FILES.replace("include/basler_fg.h", "other"),
        ] {
            assert!(vendor_library(text.as_bytes()).is_some());
        }
    }

    /// Whether the path of the directory is found in a program with this text.
    fn is_found(text: &str, directory: &str, canonical: Option<&str>, is_windows: bool) -> bool {
        let forms = forms_of(directory, canonical, is_windows);
        let forms: Vec<_> = forms.iter().map(String::as_str).collect();
        let is_in = |program: &[u8]| {
            texts_of(program).any(|text| find_any(&comparable(&text, is_windows), &forms).is_some())
        };
        let text = format!("before\0{text}\0after");
        let wide: Vec<_> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let is_found = is_in(text.as_bytes());
        for wide in [&wide[..], &[b"x", &wide[..]].concat()] {
            assert_eq!(is_in(wide), is_found, "{text} as UTF-16");
        }
        is_found
    }

    #[test]
    fn every_form_of_a_path_on_windows_is_found() {
        for directory in [
            r"C:\Users\Some One\work",
            r"C:\Users\Some One\work\",
            r"\\?\C:\Users\Some One\work",
            "C:/Users/Some One/work",
        ] {
            for text in [
                r"C:\Users\Some One\work\src\main.rs",
                r"C:\Users\Some One\work/src/main.rs",
                "C:/Users/Some One/work/src/main.rs",
                r"C:/Users\Some One/work\src/main.rs",
                r"\\?\C:\Users\Some One\work\src\main.rs",
                r"C:\\Users\\Some One\\work\\src\\main.rs",
                r"c:\users\some one\WORK\program.pdb",
                r"C:\Users\Some One\work",
            ] {
                assert!(is_found(text, directory, None, true), "{directory}: {text}");
            }
            for text in [
                r"C:\Users\Some One\workshop\main.rs",
                r"D:\Users\Some One\work\main.rs",
                r"\cam-recorder\src\main.rs",
            ] {
                assert!(
                    !is_found(text, directory, None, true),
                    "{directory}: {text}"
                );
            }
        }
    }

    #[test]
    fn short_and_long_names_are_found() {
        let short = r"C:\Users\RUNNER~1\work";
        let long = r"\\?\C:\Users\runneradmin\work";
        for text in [
            r"C:\Users\RUNNER~1\work\main.rs",
            r"C:\Users\runneradmin\work/main.rs",
        ] {
            assert!(is_found(text, short, Some(long), true), "{text}");
        }
    }

    #[test]
    fn a_path_with_other_letters_is_found() {
        let text = r"C:\Users\Zoë Ä\work\main.rs";
        assert!(is_found(text, r"C:\Users\Zoë Ä\work", None, true));
    }

    #[test]
    fn elsewhere_only_the_exact_path_is_found() {
        let is_found = |text| is_found(text, "/home/somebody/", None, false);
        assert!(is_found("/home/somebody/src/main.rs"));
        assert!(is_found("/home/somebody"));
        assert!(!is_found("/home/somebody-else/main.rs"));
        assert!(!is_found("/HOME/somebody/main.rs"));
        assert!(!is_found(r"\home\somebody\main.rs"));
    }

    #[test]
    fn the_root_of_a_disk_is_not_searched() {
        assert_eq!(forms_of("/", Some("/"), false), [""; 0]);
        assert_eq!(forms_of(r"C:\", Some(r"\\?\C:\"), true), [""; 0]);
    }
}
