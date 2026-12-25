//! Writing under a temporary name and publishing without overwriting.

use std::{fs::File, io, path::PathBuf, sync::Arc};

use rustix::fs::OFlags;

use crate::directory::{self, Directory, NameState};

/// The steps from a written file to its final name, in this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishStep {
    /// The temporary name must be the only name of the file.
    Check,
    SyncFile,
    /// Giving the file its final name, which fails if the name is taken.
    Link,
    /// Making the final name survive a power failure.
    SyncDirectory,
    RemoveTemporaryName,
    /// Making the removal survive a power failure. Without it both names can
    /// come back.
    SyncRemoval,
}

/// A file of this process that has only its temporary name.
pub(crate) struct Staged {
    directory: Arc<Directory>,
    temporary_name: String,
    file: File,
    sync_failed: bool,
}

impl Staged {
    /// Creates the file, which must not exist under its temporary name.
    pub fn create(directory: &Arc<Directory>, temporary_name: String) -> io::Result<Self> {
        Ok(Self {
            file: directory.create_file(&temporary_name, OFlags::RDWR)?,
            directory: Arc::clone(directory),
            temporary_name,
            sync_failed: false,
        })
    }

    pub fn directory(&self) -> &Directory {
        &self.directory
    }

    pub fn file(&self) -> &File {
        &self.file
    }

    pub fn into_file(self) -> File {
        self.file
    }

    pub fn temporary_name(&self) -> &str {
        &self.temporary_name
    }

    pub fn write(&self, content: &[u8]) -> io::Result<()> {
        self.directory
            .write(&self.temporary_name, &self.file, content)
    }

    /// Gives the file its final name and takes the temporary one away.
    ///
    /// After an error at [`PublishStep::Link`] or earlier the final name does
    /// not lead to the file. After a later one it does.
    pub fn publish(&mut self, final_name: &str) -> Result<(), (PublishStep, io::Error)> {
        let at = |step| move |error| (step, error);
        self.check().map_err(at(PublishStep::Check))?;
        self.sync_file().map_err(at(PublishStep::SyncFile))?;
        if let Err(error) = self.directory.link(&self.file, final_name) {
            // A network file system can create the link and lose the answer.
            if self.state_of(final_name) != NameState::ThisFile {
                return Err((PublishStep::Link, error));
            }
        }
        self.directory
            .sync()
            .map_err(at(PublishStep::SyncDirectory))?;
        self.remove(&self.temporary_name)
            .map_err(at(PublishStep::RemoveTemporaryName))?;
        self.directory.sync().map_err(at(PublishStep::SyncRemoval))
    }

    /// Makes the file survive a power failure under its temporary name.
    pub fn keep(&mut self) -> Result<(), (PublishStep, io::Error)> {
        let at = |step| move |error| (step, error);
        self.check().map_err(at(PublishStep::Check))?;
        self.sync_file().map_err(at(PublishStep::SyncFile))?;
        self.directory
            .sync()
            .map_err(at(PublishStep::SyncDirectory))
    }

    fn check(&self) -> io::Result<()> {
        match self.state_of(&self.temporary_name) {
            NameState::ThisFile if directory::link_count(&self.file)? == 1 => Ok(()),
            NameState::ThisFile => Err(io::Error::other(
                "another program gave the file a second name",
            )),
            NameState::Unknown => Err(io::Error::other("the file cannot be examined")),
            NameState::Missing | NameState::OtherFile => {
                Err(directory::replaced(&self.temporary_name))
            }
        }
    }

    fn sync_file(&mut self) -> io::Result<()> {
        // The system reports lost data only once. Asking again would succeed
        // without the data being on the disk.
        if self.sync_failed {
            return Err(io::Error::other(
                "the disk already failed to store parts of the file",
            ));
        }
        self.directory
            .sync_file(&self.temporary_name, &self.file)
            .inspect_err(|_| self.sync_failed = true)
    }

    pub fn state_of(&self, name: &str) -> NameState {
        self.directory.state_of(name, &self.file)
    }

    /// Removes `name` if it leads to this file.
    pub fn remove(&self, name: &str) -> io::Result<()> {
        self.directory.remove_file(name, &self.file)
    }

    /// Where the file is now, preferably under `final_name`. `None` if no known
    /// path leads to it.
    pub fn location(&self, final_name: &str) -> Option<PathBuf> {
        [final_name, &self.temporary_name]
            .into_iter()
            .find(|name| self.state_of(name) == NameState::ThisFile)
            .and_then(|name| Some(self.directory.location()?.join(name)))
            .or_else(|| directory::location(&self.file))
    }
}
