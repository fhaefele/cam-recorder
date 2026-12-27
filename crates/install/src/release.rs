//! Copying a release from an archive or a directory.
//!
//! Nothing is taken over that the manifest does not name with its checksum. An
//! archive cannot choose where a file goes, because a file only ever gets a name
//! that [`Manifest`] accepts, in the directory that the caller created.

use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, BufRead, BufReader, Read},
    path::Path,
};

use flate2::bufread::GzDecoder;

use crate::{
    Error,
    disk::{CopyError, Disk, PLAIN, PROGRAM},
    manifest::{CAMERA_PROGRAM, FileRecord, MANIFEST, Manifest, is_program},
};

const LONGEST_MANIFEST: u64 = 1 << 20;

/// How much of the zeros that fill an archive is read. `tar` writes 10 KiB.
const LONGEST_END: u64 = 1 << 20;

/// A release that was read completely and is for this computer.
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
            source.first_file(&mut entries, &mut Top::default())?
        } else if kind.is_dir() {
            source.manifest(source.open(MANIFEST)?)?
        } else {
            return Err(source.refuse("neither an archive nor a directory"));
        };
        let release = Self {
            path,
            is_archive,
            manifest,
        };
        release.each_file(|_, record, source| {
            // One byte more shows that a file is too long.
            let source = source.take(record.size.saturating_add(1));
            match FileRecord::read(source) {
                Ok(found) if found == *record => Ok(()),
                Ok(_) => Err(CopyError::Changed),
                Err(error) => Err(CopyError::Source(error)),
            }
        })?;
        Ok(release)
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Copies the files of the manifest into a new directory and checks them again.
    pub fn copy(&self, disk: &Disk, directory: &Path) -> Result<(), Error> {
        self.each_file(|name, record, source| {
            let mode = if is_program(name) { PROGRAM } else { PLAIN };
            disk.write_new(&directory.join(name), source, record, mode)
        })
    }

    /// Hands every file of the manifest with its record to `take`, which compares it
    /// with that, and refuses a release that is not exactly what the manifest says.
    fn each_file(
        &self,
        mut take: impl FnMut(&str, &FileRecord, &mut dyn Read) -> Result<(), CopyError>,
    ) -> Result<(), Error> {
        let source = Source(self.path);
        if self.is_archive {
            return self.unpack(&source, &mut take);
        }
        self.manifest.files.iter().try_for_each(|(name, record)| {
            take(name, record, &mut source.open(name)?).map_err(|error| source.failed(name, error))
        })
    }

    fn unpack(
        &self,
        source: &Source<'_>,
        take: &mut impl FnMut(&str, &FileRecord, &mut dyn Read) -> Result<(), CopyError>,
    ) -> Result<(), Error> {
        let mut unpacked = source.unpack()?;
        let mut archive = tar::Archive::new(&mut unpacked);
        let mut entries = source.entries(&mut archive)?;
        let mut top = Top::default();
        if source.first_file(&mut entries, &mut top)? != self.manifest {
            return Err(source.refuse("changed while it was read"));
        }
        let mut found = BTreeSet::new();
        for entry in entries {
            let mut entry = entry.map_err(|error| source.unreadable(&error))?;
            let Some(name) = source.file_name(&entry, &mut top)? else {
                continue;
            };
            let record = self.manifest.files.get(&name).ok_or_else(|| {
                source.refuse(format!("contains {name:?}, which has no checksum"))
            })?;
            if !found.insert(name.clone()) {
                return Err(source.refuse(format!("contains {name} twice")));
            }
            take(&name, record, &mut entry).map_err(|error| source.failed(&name, error))?;
        }
        if let Some(missing) = self
            .manifest
            .files
            .keys()
            .find(|name| !found.contains(*name))
        {
            return Err(source.refuse(format!("{missing} is missing")));
        }
        source.check_end(unpacked)
    }
}

/// The one directory of an archive.
#[derive(Default)]
struct Top {
    name: Option<String>,
    /// Whether the archive has an entry for it, and not only for its files.
    is_listed: bool,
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

    /// Refuses everything but zeros after the last file. Reading to the end also
    /// compares the checksum of the archive itself.
    fn check_end(&self, mut unpacked: Unpacked) -> Result<(), Error> {
        let mut rest = Vec::new();
        let is_unreadable = |error| self.unreadable(&error);
        (&mut unpacked)
            .take(LONGEST_END + 1)
            .read_to_end(&mut rest)
            .map_err(is_unreadable)?;
        let is_end = rest.len() as u64 <= LONGEST_END && rest.iter().all(|byte| *byte == 0);
        // Another archive can follow the compressed one.
        if is_end
            && unpacked
                .into_inner()
                .fill_buf()
                .map_err(is_unreadable)?
                .is_empty()
        {
            Ok(())
        } else {
            Err(self.refuse("goes on after its last file"))
        }
    }

    /// Reads the manifest, which has to come before the other files.
    fn first_file<R: Read>(
        &self,
        entries: &mut tar::Entries<'_, R>,
        top: &mut Top,
    ) -> Result<Manifest, Error> {
        for entry in entries {
            let entry = entry.map_err(|error| self.unreadable(&error))?;
            match self.file_name(&entry, top)?.as_deref() {
                None => {}
                Some(MANIFEST) => return self.manifest(entry),
                Some(_) => return Err(self.refuse(format!("does not begin with {MANIFEST}"))),
            }
        }
        Err(self.refuse(format!("{MANIFEST} is missing")))
    }

    /// The name of a file in the one directory of an archive, or `None` for the
    /// directory itself. Refuses everything else. The first call sets `top`, the
    /// name of the directory.
    fn file_name<R: Read>(
        &self,
        entry: &tar::Entry<'_, R>,
        top: &mut Top,
    ) -> Result<Option<String>, Error> {
        let path = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        let kind = entry.header().entry_type();
        let mut is_top = |name: &str| {
            !matches!(name, "" | "." | "..")
                && *top.name.get_or_insert_with(|| name.to_owned()) == name
        };
        let mut parts = path.split('/');
        match (parts.next(), parts.next(), parts.next()) {
            // Nobody would look at its content or at a second one.
            (Some(name), None | Some(""), None)
                if kind.is_dir() && is_top(name) && entry.size() == 0 && !top.is_listed =>
            {
                top.is_listed = true;
                Ok(None)
            }
            (Some(top), Some(name), None) if kind.is_file() && is_top(top) => {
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
            .take(LONGEST_MANIFEST + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| self.unreadable(&error))?;
        if bytes.len() as u64 > LONGEST_MANIFEST {
            return Err(self.refuse(format!("{MANIFEST} is too long")));
        }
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

    fn failed(&self, name: &str, error: CopyError) -> Error {
        match error {
            CopyError::Source(error) => self.unreadable(&error),
            CopyError::Disk(error) => error,
            CopyError::Changed => {
                self.refuse(format!("{name} does not have the checksum in {MANIFEST}"))
            }
        }
    }
}
