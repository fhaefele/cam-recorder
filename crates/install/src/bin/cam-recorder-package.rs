//! Puts programs that were just built into the archive of a release.
//!
//! This is a tool for the build and is not installed. It refuses programs that
//! contain or need the camera SDK, which must not be passed on.
#![deny(clippy::print_stdout, clippy::print_stderr)]

use std::{
    collections::BTreeMap,
    env::consts::{ARCH, EXE_SUFFIX, OS},
    error::Error,
    fs::{self, File},
    io::{self, Write},
    path::{MAIN_SEPARATOR, Path, PathBuf},
    process::{Command, ExitCode},
};

use cam_recorder_install::manifest::{
    CAMERA_PROGRAM, FileRecord, LICENSES, MANIFEST, Manifest, is_program, sha256,
};
use clap::Parser;
use flate2::{Compression, write::GzEncoder};

/// In the order of [`LICENSES`].
const LICENSE_TEXTS: [&[u8]; 3] = [
    include_bytes!("../../../../LICENSE"),
    include_bytes!("../../../../LICENSE-APACHE"),
    include_bytes!("../../../../LICENSE-MIT"),
];

/// Names of libraries and functions of the Framegrabber SDK. A program that
/// uses them also has them in its table of symbols or libraries, on every
/// system.
const VENDOR_NAMES: [&str; 6] = [
    "fglib5",
    "siso_genicam",
    "Fg_Init",
    "Fg_FreeGrabber",
    "Fg_AcquireEx",
    "Fg_getLastErrorNumber",
];

/// Put programs into the archive of a release
///
/// Prints the path of the archive. The programs must be built from COMMIT for
/// this kind of computer, because each of them is asked for its version.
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
    // Windows accepts both separators.
    let private: Vec<_> = arguments
        .private
        .iter()
        .map(|directory| directory.trim_end_matches(MAIN_SEPARATOR))
        .filter(|directory| !directory.is_empty())
        .map(|directory| format!("{directory}{MAIN_SEPARATOR}"))
        .flat_map(|directory| [directory.replace(MAIN_SEPARATOR, "/"), directory])
        .collect();
    let private: Vec<_> = private.iter().map(String::as_str).collect();
    let mut contents = BTreeMap::new();
    let mut version = None;
    for path in &arguments.programs {
        let program =
            read_program(path, &private).map_err(|error| format!("{}: {error}", path.display()))?;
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
    for (name, text) in LICENSES.into_iter().zip(LICENSE_TEXTS) {
        contents.insert(name.to_owned(), text.to_owned());
    }
    let records = contents.iter().map(|(name, content)| {
        let record = FileRecord {
            size: content.len() as u64,
            sha256: sha256(content),
        };
        (name.clone(), record)
    });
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

fn read_program(path: &Path, private: &[&str]) -> Result<Built, Box<dyn Error>> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| is_program(name))
        .ok_or("this is not a program of cam-recorder")?;
    let content = fs::read(path)?;
    if let Some(vendor) = find_any(&content, &VENDOR_NAMES) {
        return Err(
            format!("it uses the camera SDK ({vendor}), which must not be passed on").into(),
        );
    }
    if let Some(directory) = find_any(&content, private) {
        return Err(format!("it contains the path {directory} of this computer").into());
    }
    let command = name.strip_suffix(EXE_SUFFIX).unwrap_or(name);
    if command == CAMERA_PROGRAM {
        return Err("the camera program is only built where it is used".into());
    }
    let output = Command::new(path.canonicalize()?)
        .arg("--version")
        .output()?;
    let text = String::from_utf8(output.stdout)?;
    let version = text
        .lines()
        .next()
        .and_then(|line| line.strip_prefix(command)?.strip_prefix(' '))
        .filter(|_| output.status.success())
        .ok_or("it does not print its version")?;
    Ok(Built {
        name: name.to_owned(),
        version: version.to_owned(),
        content,
    })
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
