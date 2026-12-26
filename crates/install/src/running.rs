use std::{
    env, fs,
    path::{Path, PathBuf},
};

use crate::{
    Error,
    manifest::{CAMERA_PROGRAM, CameraProgram, MANIFEST, Manifest, Measured},
    versions::read_manifest,
};

/// The installed version that the running program belongs to.
///
/// An update does not change it. The recorder must start its camera program from
/// here and not through `PATH`, so that both always have the same version.
#[derive(Clone, Debug)]
pub struct InstalledVersion {
    directory: PathBuf,
    manifest: Manifest,
}

impl InstalledVersion {
    /// `None` if the program was not installed, for example after `cargo build`.
    pub fn of_this_program() -> Result<Option<Self>, Error> {
        let program = env::current_exe()
            .and_then(fs::canonicalize)
            .map_err(|error| Error::disk("find", "the running program", error))?;
        program.parent().map_or(Ok(None), Self::in_directory)
    }

    pub(crate) fn in_directory(directory: &Path) -> Result<Option<Self>, Error> {
        if directory.join(MANIFEST).symlink_metadata().is_err() {
            return Ok(None);
        }
        let name = directory.file_name().unwrap_or_default().to_string_lossy();
        Ok(Some(Self {
            manifest: read_manifest(directory, &name)?,
            directory: directory.to_owned(),
        }))
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// The camera program and what it was built against, or `None` if this
    /// version was installed without one. Refuses a file that is not the one that
    /// was installed with this recorder.
    pub fn camera_program(&self) -> Result<Option<(PathBuf, &CameraProgram)>, Error> {
        let Some(built) = &self.manifest.camera_program else {
            return Ok(None);
        };
        let path = self.directory.join(CAMERA_PROGRAM);
        let read = || {
            let mut content = Measured::new(fs::File::open(&path)?);
            std::io::copy(&mut content, &mut std::io::sink())?;
            Ok(content.finish())
        };
        let found = read().map_err(|error| Error::disk("read", &path, error))?;
        if self.manifest.files.get(CAMERA_PROGRAM) == Some(&found) {
            Ok(Some((path, built)))
        } else {
            Err(Error::Program {
                path,
                problem: "it is not the one that was installed with this recorder".to_owned(),
            })
        }
    }
}
