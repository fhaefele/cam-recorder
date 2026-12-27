//! The licence texts of everything that the programs were built from.
//!
//! Most licences ask for their text in every copy. Which packages are in a program is
//! known only for a target, so the texts are collected when an archive is made, from
//! the source that Cargo has built.

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    error::Error,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use cam_recorder_install::manifest::{DEPENDENCY_LICENSES, RUST_LICENSES};
use serde::Deserialize;

/// The C library in the programs for Linux. The toolchain contains it without its
/// licence.
const MUSL: &str = include_str!("MUSL-COPYRIGHT");

/// The licences that the notices of the Rust library name without their text.
const RUST_TEXTS: [&str; 5] = [
    "Apache-2.0",
    "BSD-2-Clause",
    "LLVM-exception",
    "MIT",
    "Unicode-3.0",
];

/// How the files with licences begin, in lower case.
const BEGINNINGS: [&str; 6] = [
    "license",
    "licence",
    "copying",
    "copyright",
    "notice",
    "unlicense",
];

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    resolve: Resolve,
}

#[derive(Deserialize)]
struct Package {
    id: String,
    name: String,
    version: String,
    license: Option<String>,
    license_file: Option<PathBuf>,
    repository: Option<String>,
    /// `None` for a package of this repository.
    source: Option<String>,
    manifest_path: PathBuf,
}

#[derive(Deserialize)]
struct Resolve {
    nodes: Vec<Node>,
}

#[derive(Deserialize)]
struct Node {
    id: String,
    deps: Vec<Dependency>,
}

#[derive(Deserialize)]
struct Dependency {
    pkg: String,
    dep_kinds: Vec<Kind>,
}

#[derive(Deserialize)]
struct Kind {
    /// `None` for one that is not only for tests or build scripts.
    kind: Option<String>,
}

/// The name of a file in the archive and its content.
type File = (&'static str, Vec<u8>);

/// The files with the licences for `programs`, which are packages of the repository
/// in the current directory. Fails if a text is missing.
pub fn collect(programs: &[&str], target: Option<&str>) -> Result<[File; 2], Box<dyn Error>> {
    let version = output(Command::new("rustc").arg("-vV"))?;
    let this = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .ok_or("rustc does not name its target")?;
    let target = target.unwrap_or(this);
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let metadata = output(Command::new(cargo).args([
        "metadata",
        "--locked",
        "--format-version=1",
        "--filter-platform",
        target,
    ]))?;
    let mut text = dependencies(&serde_json::from_str(&metadata)?, programs)?;
    if target.ends_with("-musl") {
        section(&mut text, "musl, the C library", MUSL);
    }
    let toolchain = output(Command::new("rustc").args(["--print", "sysroot"]))?;
    let toolchain = Path::new(toolchain.trim()).join("share/doc/rust");
    for name in RUST_TEXTS {
        let content = read(&toolchain.join("licenses").join(format!("{name}.txt")))?;
        let title = format!("{name}, which {RUST_LICENSES} names");
        section(&mut text, &title, &String::from_utf8(content)?);
    }
    Ok([
        (DEPENDENCY_LICENSES, text.into_bytes()),
        (
            RUST_LICENSES,
            read(&toolchain.join("COPYRIGHT-library.html"))?,
        ),
    ])
}

fn output(command: &mut Command) -> Result<String, Box<dyn Error>> {
    let shown = format!("{command:?}");
    let output = command
        .output()
        .map_err(|error| format!("cannot run {shown}: {error}"))?;
    if !output.status.success() {
        let errors = String::from_utf8_lossy(&output.stderr);
        return Err(format!("{shown} failed: {errors}").into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))
}

fn section(text: &mut String, title: &str, content: &str) {
    let line = "=".repeat(80);
    let content = content.trim_matches(['\r', '\n']).replace('\r', "");
    let _ = write!(text, "\n{line}\n{title}\n{line}\n\n{content}\n");
}

/// The texts of all packages that `programs` contain. One that several packages have
/// is there once.
fn dependencies(metadata: &Metadata, programs: &[&str]) -> Result<String, Box<dyn Error>> {
    let mut text = "The programs in this archive contain these packages:\n\n".to_owned();
    let mut texts: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for package in contained(metadata, programs)? {
        let name = format!("{} {}", package.name, package.version);
        let license = package.license.as_deref().unwrap_or("see below");
        let repository = package.repository.as_deref().unwrap_or_default();
        let _ = writeln!(text, "{name}: {license} {repository}");
        for content in texts_of(package)? {
            texts.entry(content).or_default().insert(name.clone());
        }
    }
    let mut texts: Vec<_> = texts
        .into_iter()
        .map(|(content, names)| {
            let names: Vec<_> = names.into_iter().collect();
            (names.join(", "), content)
        })
        .collect();
    texts.sort();
    for (names, content) in texts {
        section(&mut text, &names, &content);
    }
    Ok(text)
}

/// The packages of others in the programs, in the order of their names.
fn contained<'m>(
    metadata: &'m Metadata,
    programs: &[&str],
) -> Result<Vec<&'m Package>, Box<dyn Error>> {
    let nodes: BTreeMap<_, _> = metadata
        .resolve
        .nodes
        .iter()
        .map(|node| (&*node.id, node))
        .collect();
    let mut left = Vec::new();
    for program in programs {
        let mut packages = metadata.packages.iter();
        let own = packages.find(|own| own.source.is_none() && own.name == *program);
        left.push(&*own.ok_or(format!("no package is called {program}"))?.id);
    }
    let mut found = BTreeSet::new();
    while let Some(id) = left.pop() {
        if !found.insert(id) {
            continue;
        }
        let node = nodes.get(id).ok_or(format!("Cargo does not know {id}"))?;
        let is_built_in = |own: &&Dependency| own.dep_kinds.iter().any(|kind| kind.kind.is_none());
        left.extend(node.deps.iter().filter(is_built_in).map(|own| &*own.pkg));
    }
    let mut packages: Vec<_> = metadata
        .packages
        .iter()
        .filter(|package| package.source.is_some() && found.contains(&*package.id))
        .collect();
    packages.sort_by_key(|package| (&package.name, &package.version));
    Ok(packages)
}

fn texts_of(package: &Package) -> Result<Vec<String>, Box<dyn Error>> {
    let directory = package.manifest_path.parent().unwrap_or(Path::new("."));
    let mut paths: BTreeSet<_> = package
        .license_file
        .iter()
        .map(|file| directory.join(file))
        .collect();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if BEGINNINGS.iter().any(|begin| name.starts_with(begin)) && entry.path().is_file() {
            paths.insert(entry.path());
        }
    }
    // These packages also contain code with a separate licence. Require its
    // text even when the ordinary search found other licences in the same crate.
    let bundled = match package.name.as_str() {
        "libz-sys" => Some(directory.join("src/zlib/LICENSE")),
        "libdeflate-sys" => Some(directory.join("libdeflate/COPYING")),
        "jpeg-encoder" => Some(directory.join("LICENSE-IJG")),
        _ => None,
    };
    if let Some(path) = &bundled {
        // LICENSE-IJG is in the top-level directory too.
        paths.remove(path);
    }

    let mut texts = Vec::new();
    for path in paths {
        let content = String::from_utf8(read(&path)?)?;
        if !content.trim().is_empty() {
            texts.push(content);
        }
    }
    // The bindings offer either licence but ship neither text.
    if texts.is_empty()
        && package.name == "hdf5-metno-sys"
        && package.license.as_deref() == Some("MIT OR Apache-2.0")
    {
        texts.push(super::APACHE_LICENSE.to_owned());
    }
    if texts.is_empty() {
        return Err(format!(
            "{} {} has no licence text in {}",
            package.name,
            package.version,
            directory.display()
        )
        .into());
    }
    if let Some(path) = bundled {
        let content = String::from_utf8(read(&path)?)?;
        if content.trim().is_empty() {
            return Err(format!("{} has no licence text", path.display()).into());
        }
        if package.name == "jpeg-encoder" {
            // Condition 2 asks for this acknowledgement with executable copies.
            let credit =
                "This software is based in part on the work of the Independent JPEG Group.";
            texts.push(format!("{credit}\n\n{content}"));
        } else {
            texts.push(content);
        }
    }
    Ok(texts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn the_writer_includes_the_licences_of_its_c_libraries() {
        let target = Some("x86_64-unknown-linux-musl");
        let [(_, text), _] = collect(&["cam-recorder-writer"], target).unwrap();
        let text = String::from_utf8(text).unwrap();
        for notice in [
            "Portions of HDF5 were developed with support from",
            // The HDF5 notice also names both authors of zlib.
            "Copyright notice:\n\n (C) 1995-",
            "Copyright 2016 Eric Biggers",
        ] {
            assert!(text.contains(notice), "{notice}");
        }
    }

    /// A program with a dependency, which has one itself, and one for tests.
    fn metadata(directory: &Path) -> Metadata {
        let package = |name: &str, source: Option<&str>| {
            let manifest = directory.join(name).join("Cargo.toml");
            fs::create_dir_all(manifest.parent().unwrap()).unwrap();
            serde_json::json!({
                "id": name, "name": name, "version": "1.2.3", "license": "MIT",
                "license_file": null, "repository": null, "source": source,
                "manifest_path": manifest,
            })
        };
        let node = |name: &str, needs: &[(&str, Option<&str>)]| {
            let needs: Vec<_> = needs
                .iter()
                .map(|(name, kind)| serde_json::json!({"pkg": name, "dep_kinds": [{"kind": kind}]}))
                .collect();
            serde_json::json!({"id": name, "deps": needs})
        };
        serde_json::from_value(serde_json::json!({
            "packages": [
                package("program", None),
                package("direct", Some("registry")),
                package("indirect", Some("registry")),
                package("tests", Some("registry")),
            ],
            "resolve": {"nodes": [
                node("program", &[("direct", None), ("tests", Some("dev"))]),
                node("direct", &[("indirect", None)]),
                node("indirect", &[]),
                node("tests", &[]),
            ]},
        }))
        .unwrap()
    }

    #[test]
    fn only_a_program_with_the_jpeg_encoder_needs_the_ijg_notice() {
        let directory = tempfile::tempdir().unwrap();
        let mut metadata = metadata(directory.path());
        let encoder = metadata
            .packages
            .iter_mut()
            .find(|p| p.id == "indirect")
            .unwrap();
        encoder.name = "jpeg-encoder".into();
        encoder.version = "0.7.1".into();
        encoder.license = Some("(MIT OR Apache-2.0) AND IJG".into());
        let write = |file: &str, text: &str| fs::write(directory.path().join(file), text).unwrap();
        write("direct/LICENSE", "other dependency");
        write("indirect/LICENSE-MIT", "encoder licence");
        write("indirect/LICENSE-APACHE", "second encoder licence");
        let collect = || dependencies(&metadata, &["program"]);
        let missing = || {
            let error = collect().unwrap_err();
            assert!(error.to_string().contains("LICENSE-IJG"), "{error}");
        };
        missing();
        write("indirect/LICENSE-IJG", " \n");
        missing();
        write("indirect/LICENSE-IJG", "separate licence");
        let text = collect().unwrap();
        let credit = "This software is based in part on the work of the Independent JPEG Group.";
        assert_eq!(text.matches(credit).count(), 1);
        assert_eq!(text.matches("separate licence").count(), 1);
        assert!(text.contains("second encoder licence"));

        metadata
            .resolve
            .nodes
            .iter_mut()
            .find(|node| node.id == "direct")
            .unwrap()
            .deps
            .clear();
        let text = dependencies(&metadata, &["program"]).unwrap();
        assert!(!text.contains(credit) && !text.contains("separate licence"));
    }

    #[test]
    fn a_missing_text_is_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let metadata = metadata(directory.path());
        let write = |file: &str, text: &str| fs::write(directory.path().join(file), text).unwrap();
        write("direct/LICENSE-MIT", "the same text");
        let error = dependencies(&metadata, &["program"]).unwrap_err();
        assert!(error.to_string().contains("indirect 1.2.3 has no licence"));
        write("indirect/COPYING", " \n");
        assert!(dependencies(&metadata, &["program"]).is_err());

        write("indirect/COPYING", "the same text");
        write("indirect/NOTICE.txt", "another text");
        let text = dependencies(&metadata, &["program"]).unwrap();
        assert_eq!(text.matches("the same text").count(), 1);
        assert!(text.contains("\ndirect 1.2.3, indirect 1.2.3\n"), "{text}");
        assert!(text.contains("another text") && !text.contains("tests 1.2.3"));
        assert!(dependencies(&metadata, &["other"]).is_err());
    }
}
