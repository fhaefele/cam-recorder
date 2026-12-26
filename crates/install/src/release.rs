//! Copying a release from an archive or a directory.
//!
//! Nothing is taken over that the manifest does not name with its checksum. An
//! archive cannot choose where a file goes, because a file only ever gets a name
//! that [`Manifest`] accepts, in the directory that the caller created.

use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, BufReader, Read},
    path::Path,
};

use flate2::read::GzDecoder;

use crate::{
    Error,
    disk::{CopyError, Disk},
    manifest::{CAMERA_PROGRAM, FileRecord, MANIFEST, Manifest, Measured, is_program},
};

const LONGEST_MANIFEST: u64 = 1 << 20;

/// Copies the files of the release at `path` into an empty directory and checks
/// them. The manifest is only returned.
pub(crate) fn copy(disk: &Disk, path: &Path, directory: &Path) -> Result<Manifest, Error> {
    let release = Release {
        disk,
        path,
        directory,
    };
    let kind = path
        .metadata()
        .map_err(|error| release.unreadable(&error))?
        .file_type();
    if kind.is_dir() {
        release.copy_directory()
    } else if kind.is_file() {
        release.copy_archive()
    } else {
        Err(release.refuse("neither an archive nor a directory"))
    }
}

struct Release<'a> {
    disk: &'a Disk,
    path: &'a Path,
    directory: &'a Path,
}

impl Release<'_> {
    fn refuse(&self, problem: impl Into<String>) -> Error {
        Error::Release {
            path: self.path.to_owned(),
            problem: problem.into(),
        }
    }

    fn unreadable(&self, error: &io::Error) -> Error {
        self.refuse(format!("cannot be read: {error}"))
    }

    fn copy_directory(&self) -> Result<Manifest, Error> {
        let open = |name: &str| {
            let path = self.path.join(name);
            // Looks first, because opening a named pipe would wait for a writer.
            match path.symlink_metadata() {
                Ok(found) if found.is_file() => {
                    File::open(&path).map_err(|error| self.unreadable(&error))
                }
                Ok(_) => Err(self.refuse(format!("{name} is not a regular file"))),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    Err(self.refuse(format!("{name} is missing")))
                }
                Err(error) => Err(self.unreadable(&error)),
            }
        };
        let manifest = self.manifest(open(MANIFEST)?)?;
        for (name, record) in &manifest.files {
            self.copy_file(name, record, open(name)?)?;
        }
        Ok(manifest)
    }

    fn copy_archive(&self) -> Result<Manifest, Error> {
        let unreadable = |error: io::Error| self.unreadable(&error);
        let file = File::open(self.path).map_err(unreadable)?;
        let mut unpacked = GzDecoder::new(BufReader::new(file));
        let mut archive = tar::Archive::new(&mut unpacked);
        let mut manifest: Option<Manifest> = None;
        let mut copied = BTreeSet::new();
        for entry in archive.entries().map_err(unreadable)? {
            let entry = entry.map_err(unreadable)?;
            let path = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
            let kind = entry.header().entry_type();
            let mut parts = path.split('/');
            let name = match (parts.next(), parts.next(), parts.next()) {
                (Some(top), None | Some(""), None) if kind.is_dir() && is_plain(top) => continue,
                (Some(top), Some(name), None) if kind.is_file() && is_plain(top) => name,
                _ => {
                    return Err(self.refuse(format!(
                        "contains {path:?}, which is not a file of a release"
                    )));
                }
            };
            match &manifest {
                None if name == MANIFEST => manifest = Some(self.manifest(entry)?),
                None => return Err(self.refuse(format!("does not begin with {MANIFEST}"))),
                Some(manifest) => {
                    let record = manifest.files.get(name).ok_or_else(|| {
                        self.refuse(format!("contains {path:?}, which has no checksum"))
                    })?;
                    if !copied.insert(name.to_owned()) {
                        return Err(self.refuse(format!("contains {name} twice")));
                    }
                    self.copy_file(name, record, entry)?;
                }
            }
        }
        // The checksum of the archive itself comes after its last file.
        let rest = io::copy(&mut unpacked.take(LONGEST_MANIFEST), &mut io::sink());
        if rest.map_err(unreadable)? == LONGEST_MANIFEST {
            return Err(self.refuse("goes on after its last file"));
        }
        let manifest = manifest.ok_or_else(|| self.refuse(format!("{MANIFEST} is missing")))?;
        match manifest.files.keys().find(|name| !copied.contains(*name)) {
            Some(missing) => Err(self.refuse(format!("{missing} is missing"))),
            None => Ok(manifest),
        }
    }

    fn manifest(&self, source: impl Read) -> Result<Manifest, Error> {
        let mut bytes = Vec::new();
        source
            .take(LONGEST_MANIFEST)
            .read_to_end(&mut bytes)
            .map_err(|error| self.unreadable(&error))?;
        let manifest =
            Manifest::from_bytes(&bytes).map_err(|error| Error::manifest(self.path, &error))?;
        if !manifest.fits_this_computer() {
            return Err(Error::OtherComputer {
                release: format!("{} on {}", manifest.system, manifest.architecture),
                this: format!("{} on {}", std::env::consts::OS, std::env::consts::ARCH),
            });
        }
        if manifest.camera_program.is_some() {
            return Err(self.refuse(format!(
                "contains {CAMERA_PROGRAM}, which must be built on the computer with the cameras"
            )));
        }
        Ok(manifest)
    }

    fn copy_file(&self, name: &str, record: &FileRecord, source: impl Read) -> Result<(), Error> {
        // One byte more shows that a file is too long.
        let mut source = Measured::new(source.take(record.size.saturating_add(1)));
        let path = self.directory.join(name);
        self.disk
            .write_new(&path, &mut source, is_program(name))
            .map_err(|error| match error {
                CopyError::Source(error) => self.unreadable(&error),
                CopyError::Disk(error) => error,
            })?;
        if source.finish() == *record {
            Ok(())
        } else {
            Err(self.refuse(format!("{name} does not have the checksum in {MANIFEST}")))
        }
    }
}

fn is_plain(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
}
