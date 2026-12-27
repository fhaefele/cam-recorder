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
    disk::{CopyError, Disk, PLAIN, PROGRAM},
    manifest::{CAMERA_PROGRAM, FileRecord, MANIFEST, Manifest, Measured, is_program},
};

const LONGEST_MANIFEST: u64 = 1 << 20;

/// A release whose manifest was read and is for this computer.
pub(crate) struct Release<'a> {
    path: &'a Path,
    is_archive: bool,
    manifest: Manifest,
}

impl<'a> Release<'a> {
    pub fn open(path: &'a Path) -> Result<Self, Error> {
        let source = Source(path);
        let kind = path
            .metadata()
            .map_err(|error| source.unreadable(&error))?
            .file_type();
        let is_archive = kind.is_file();
        let manifest = if is_archive {
            let mut unpacked = source.unpack()?;
            let mut archive = tar::Archive::new(&mut unpacked);
            let mut entries = source.entries(&mut archive)?;
            source.first_file(&mut entries)?
        } else if kind.is_dir() {
            source.manifest(source.open(MANIFEST)?)?
        } else {
            return Err(source.refuse("neither an archive nor a directory"));
        };
        Ok(Self {
            path,
            is_archive,
            manifest,
        })
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Copies the files of the manifest into a new directory and checks them.
    pub fn copy(&self, disk: &Disk, directory: &Path) -> Result<(), Error> {
        let source = Source(self.path);
        if self.is_archive {
            return self.unpack(&source, disk, directory);
        }
        self.manifest.files.iter().try_for_each(|(name, record)| {
            source.copy(disk, name, record, source.open(name)?, directory)
        })
    }

    fn unpack(&self, source: &Source<'_>, disk: &Disk, directory: &Path) -> Result<(), Error> {
        let mut unpacked = source.unpack()?;
        let mut archive = tar::Archive::new(&mut unpacked);
        let mut entries = source.entries(&mut archive)?;
        if source.first_file(&mut entries)? != self.manifest {
            return Err(source.refuse("changed while it was read"));
        }
        let mut copied = BTreeSet::new();
        for entry in entries {
            let entry = entry.map_err(|error| source.unreadable(&error))?;
            let Some(name) = source.file_name(&entry)? else {
                continue;
            };
            let record = self.manifest.files.get(&name).ok_or_else(|| {
                source.refuse(format!("contains {name:?}, which has no checksum"))
            })?;
            source.copy(disk, &name, record, entry, directory)?;
            copied.insert(name);
        }
        // The checksum of the archive itself comes after its last file.
        let rest = io::copy(&mut unpacked.take(LONGEST_MANIFEST), &mut io::sink());
        if rest.map_err(|error| source.unreadable(&error))? == LONGEST_MANIFEST {
            return Err(source.refuse("goes on after its last file"));
        }
        match self
            .manifest
            .files
            .keys()
            .find(|name| !copied.contains(*name))
        {
            Some(missing) => Err(source.refuse(format!("{missing} is missing"))),
            None => Ok(()),
        }
    }
}

type Unpacked = GzDecoder<BufReader<File>>;

struct Source<'a>(&'a Path);

impl Source<'_> {
    fn refuse(&self, problem: impl Into<String>) -> Error {
        Error::Release {
            path: self.0.to_owned(),
            problem: problem.into(),
        }
    }

    fn unreadable(&self, error: &io::Error) -> Error {
        self.refuse(format!("cannot be read: {error}"))
    }

    /// Opens a file of a release that is a directory.
    fn open(&self, name: &str) -> Result<File, Error> {
        let path = self.0.join(name);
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
    }

    fn unpack(&self) -> Result<Unpacked, Error> {
        let file = File::open(self.0).map_err(|error| self.unreadable(&error))?;
        Ok(GzDecoder::new(BufReader::new(file)))
    }

    fn entries<'r, R: Read>(
        &self,
        archive: &'r mut tar::Archive<R>,
    ) -> Result<tar::Entries<'r, R>, Error> {
        // Otherwise the library reads a long name into memory before it is seen
        // here, whatever its size. A release has none.
        let entries = archive.entries().map_err(|error| self.unreadable(&error))?;
        Ok(entries.raw(true))
    }

    /// Reads the manifest, which has to come before the other files.
    fn first_file<R: Read>(&self, entries: &mut tar::Entries<'_, R>) -> Result<Manifest, Error> {
        for entry in entries {
            let entry = entry.map_err(|error| self.unreadable(&error))?;
            match self.file_name(&entry)?.as_deref() {
                None => {}
                Some(MANIFEST) => return self.manifest(entry),
                Some(_) => return Err(self.refuse(format!("does not begin with {MANIFEST}"))),
            }
        }
        Err(self.refuse(format!("{MANIFEST} is missing")))
    }

    /// The name of a file in the one directory of an archive, or `None` for the
    /// directory itself. Refuses everything else.
    fn file_name<R: Read>(&self, entry: &tar::Entry<'_, R>) -> Result<Option<String>, Error> {
        let path = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        let kind = entry.header().entry_type();
        let is_plain = |name: &str| !matches!(name, "" | "." | "..");
        let mut parts = path.split('/');
        match (parts.next(), parts.next(), parts.next()) {
            (Some(top), None | Some(""), None) if kind.is_dir() && is_plain(top) => Ok(None),
            (Some(top), Some(name), None) if kind.is_file() && is_plain(top) => {
                Ok(Some(name.to_owned()))
            }
            _ => Err(self.refuse(format!(
                "contains {path:?}, which is not a file of a release"
            ))),
        }
    }

    fn manifest(&self, source: impl Read) -> Result<Manifest, Error> {
        let mut bytes = Vec::new();
        source
            .take(LONGEST_MANIFEST)
            .read_to_end(&mut bytes)
            .map_err(|error| self.unreadable(&error))?;
        let manifest =
            Manifest::from_bytes(&bytes).map_err(|error| self.refuse(error.to_string()))?;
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

    fn copy(
        &self,
        disk: &Disk,
        name: &str,
        record: &FileRecord,
        source: impl Read,
        directory: &Path,
    ) -> Result<(), Error> {
        let path = directory.join(name);
        if path.symlink_metadata().is_ok() {
            return Err(self.refuse(format!("contains {name} twice")));
        }
        // One byte more shows that a file is too long.
        let mut source = Measured::new(source.take(record.size.saturating_add(1)));
        let mode = if is_program(name) { PROGRAM } else { PLAIN };
        disk.write_new(&path, &mut source, mode)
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
