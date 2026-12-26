//! Writing under a temporary name and publishing without overwriting.

use std::{fs::File, io, path::PathBuf, sync::Arc};

use rustix::fs::OFlags;

use crate::{
    directory::{self, Directory, Leftover, NameState, NotCreated},
    state::{DataLocation, Durability, FileState, Published},
};

/// The steps from a written file to its final name, in this order.
///
/// A file that stays unfinished goes through the first three.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishStep {
    SyncFile,
    /// Making the temporary name survive a power failure.
    SyncTemporaryName,
    /// The temporary name must be the only name of the file.
    CheckTemporaryName,
    /// Giving the file its final name, which fails if the name is taken.
    Link,
    /// Making the final name survive a power failure.
    SyncFinalName,
    /// Happens only while the final name leads to the file.
    RemoveTemporaryName,
    /// Making the removal survive a power failure. Without it both names can
    /// come back.
    SyncRemoval,
    /// The final name must still lead to the file.
    CheckFinalName,
    /// Finding the path of the stored file.
    Locate,
}

type Failure = (PublishStep, io::Error);

fn at(step: PublishStep) -> impl FnOnce(io::Error) -> Failure {
    move |error| (step, error)
}

/// A name in the directory of the file.
struct Name {
    text: String,
    /// Whether the directory was synced while the file had the name.
    synced: bool,
}

/// A file of this process that starts with only its temporary name.
pub(crate) struct Staged {
    directory: Arc<Directory>,
    temporary_name: Name,
    final_name: Name,
    file: File,
    sync_failed: bool,
    published: Published,
}

impl Staged {
    /// Creates the file, which must not exist under its temporary name.
    pub fn create(
        directory: &Arc<Directory>,
        temporary_name: String,
        final_name: String,
    ) -> Result<Self, NotCreated> {
        Ok(Self {
            file: directory.create_file(&temporary_name, OFlags::RDWR)?,
            directory: Arc::clone(directory),
            temporary_name: Name {
                text: temporary_name,
                synced: true,
            },
            final_name: Name {
                text: final_name,
                synced: false,
            },
            sync_failed: false,
            published: Published::No,
        })
    }

    pub fn file(&self) -> &File {
        &self.file
    }

    /// The final path in the directory as it was opened.
    pub fn final_path(&self) -> PathBuf {
        self.directory.path().join(&self.final_name.text)
    }

    /// The temporary path in the directory as it was opened.
    pub fn temporary_path(&self) -> PathBuf {
        self.directory.path().join(&self.temporary_name.text)
    }

    pub fn write(&self, content: &[u8]) -> io::Result<()> {
        self.directory
            .write(&self.temporary_name.text, &self.file, content)
    }

    /// Gives the file its final name and takes the temporary one away.
    ///
    /// Whatever fails, [`state`](Self::state) tells what became of the file.
    pub fn publish(&mut self) -> Result<(), Failure> {
        self.store()?;
        self.link().map_err(at(PublishStep::Link))?;
        self.directory
            .sync()
            .map_err(at(PublishStep::SyncFinalName))?;
        self.final_name.synced = true;
        self.directory
            .remove_second_name(&self.temporary_name.text, &self.final_name.text, &self.file)
            .map_err(at(PublishStep::RemoveTemporaryName))?;
        self.directory
            .sync()
            .map_err(at(PublishStep::SyncRemoval))?;
        self.check(&self.final_name)
            .map_err(at(PublishStep::CheckFinalName))
    }

    /// Makes the file survive a power failure under its temporary name.
    pub fn store(&mut self) -> Result<(), Failure> {
        // The data gets to the disk first, whatever happened to its name.
        let file = self.sync_file();
        let directory = self.directory.sync();
        self.temporary_name.synced = directory.is_ok();
        file.map_err(at(PublishStep::SyncFile))?;
        directory.map_err(at(PublishStep::SyncTemporaryName))?;
        self.check(&self.temporary_name)
            .and_then(|()| match directory::link_count(&self.file)? {
                1 => Ok(()),
                _ => Err(io::Error::other(
                    "another program gave the file a second name",
                )),
            })
            .map_err(at(PublishStep::CheckTemporaryName))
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
            .sync_file(&self.temporary_name.text, &self.file)
            .inspect_err(|_| self.sync_failed = true)
    }

    fn link(&mut self) -> io::Result<()> {
        let result = self.directory.link(&self.file, &self.final_name.text);
        // A network file system can create the link and lose the answer.
        self.published = match (&result, self.name_state(&self.final_name)) {
            (Ok(()), _) | (Err(_), NameState::ThisFile) => Published::Yes,
            // The link would be the second name, wherever it was moved.
            (Err(_), NameState::Missing | NameState::OtherFile)
                if directory::link_count(&self.file).is_ok_and(|count| count <= 1) =>
            {
                Published::No
            }
            (Err(_), _) => Published::Unclear,
        };
        match self.published {
            Published::Yes => Ok(()),
            Published::No | Published::Unclear => result,
        }
    }

    fn check(&self, name: &Name) -> io::Result<()> {
        match self.name_state(name) {
            NameState::ThisFile => Ok(()),
            NameState::Unknown => Err(io::Error::other(format!(
                "{} cannot be examined",
                name.text
            ))),
            NameState::Missing | NameState::OtherFile => Err(directory::replaced(&name.text)),
        }
    }

    fn name_state(&self, name: &Name) -> NameState {
        self.directory.state_of(&name.text, &self.file)
    }

    /// Removes both names, also the last one of a complete file. Returns what
    /// may still be there.
    pub fn discard(self) -> Vec<Leftover> {
        [&self.final_name, &self.temporary_name]
            .into_iter()
            .filter_map(|name| self.directory.discard_file(&name.text, &self.file))
            .collect()
    }

    /// Opens the published file once more, by its final name.
    pub fn reopen(&self) -> io::Result<File> {
        self.directory
            .reopen_file(&self.final_name.text, &self.file)
    }

    /// Finds out what is true of the file now.
    pub fn state(&self) -> FileState {
        let final_name = self.name_state(&self.final_name);
        let temporary_name = self.name_state(&self.temporary_name);
        let mut own = Vec::new();
        if temporary_name == NameState::ThisFile {
            own.push(&self.temporary_name);
        }
        if final_name == NameState::ThisFile {
            own.push(&self.final_name);
        }
        // The name that the recorder gave the file last comes first.
        if self.published != Published::No {
            own.reverse();
        }
        let path = own
            .first()
            .and_then(|name| Some(self.directory.location()?.join(&name.text)))
            .or_else(|| directory::location(&self.file));
        FileState {
            published: self.published,
            final_name,
            temporary_name,
            data: match path {
                Some(path) => DataLocation::At(path),
                None if matches!(directory::link_count(&self.file), Ok(0)) => DataLocation::Lost,
                None => DataLocation::Unknown,
            },
            durability: if self.sync_failed {
                Durability::Damaged
            } else if own.iter().any(|name| name.synced) {
                Durability::Synced
            } else {
                Durability::NotSynced
            },
        }
    }
}
