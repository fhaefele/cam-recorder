//! Writing under a temporary name and publishing without overwriting.

use std::{fs::File, io, path::PathBuf, sync::Arc};

use rustix::fs::OFlags;

use crate::{
    directory::{self, Directory, Leftover, LinkError, NameState, NotCreated, NotRemoved},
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
    /// The final name must lead to the file before the temporary one goes.
    CheckFinalName,
    RemoveTemporaryName,
    /// Making the removal survive a power failure. Without it both names can
    /// come back.
    SyncRemoval,
    /// The last look, which decides. The file must have the name that it was
    /// given, and its path must be known.
    Confirm,
}

type Failure = (PublishStep, io::Error);

fn at(step: PublishStep) -> impl FnOnce(io::Error) -> Failure {
    move |error| (step, error)
}

/// A file that was not stored as it should be.
#[derive(Debug)]
pub(crate) struct NotStored {
    pub step: PublishStep,
    pub source: io::Error,
    pub state: FileState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Goal {
    Publish,
    Keep,
}

fn second_name() -> io::Error {
    io::Error::other("another program gave the file a second name")
}

/// A name in the directory of the file.
struct Name {
    text: String,
    /// Whether the directory was synced after the recorder gave the file the
    /// name.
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
    /// The file, opened by its final name after the recorder gave it.
    published_file: Option<File>,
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
            published_file: None,
        })
    }

    pub fn published(&self) -> Published {
        self.published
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

    /// Gives the file its final name, takes the temporary one away and returns
    /// where the file is.
    pub fn publish(&mut self) -> Result<PathBuf, NotStored> {
        let result = self.give_final_name();
        self.conclude(Goal::Publish, result)
    }

    /// Makes the file survive a power failure under its temporary name and
    /// returns where it is.
    pub fn keep(&mut self) -> Result<PathBuf, NotStored> {
        let result = self.store();
        self.conclude(Goal::Keep, result)
    }

    /// Looks at the file once. The result and everything that is said about it
    /// come from this look.
    pub fn conclude(&self, goal: Goal, result: Result<(), Failure>) -> Result<PathBuf, NotStored> {
        let state = self.state();
        let (step, source) = match result {
            Err(failure) => failure,
            Ok(()) => match self.confirm(goal, &state) {
                Ok(path) => return Ok(path),
                Err(source) => (PublishStep::Confirm, source),
            },
        };
        Err(NotStored {
            step,
            source,
            state,
        })
    }

    fn confirm(&self, goal: Goal, state: &FileState) -> io::Result<PathBuf> {
        let (name, found) = match goal {
            Goal::Publish => (&self.final_name, state.final_name),
            Goal::Keep => (&self.temporary_name, state.temporary_name),
        };
        self.expect(name, found)?;
        if goal == Goal::Keep && state.final_name == NameState::ThisFile {
            return Err(second_name());
        }
        match &state.data {
            DataLocation::At(path) => Ok(path.clone()),
            DataLocation::Unknown | DataLocation::Lost => {
                Err(io::Error::other("the system gives no path for it"))
            }
        }
    }

    /// The steps of [`publish`](Self::publish).
    pub fn give_final_name(&mut self) -> Result<(), Failure> {
        self.store()?;
        self.link().map_err(at(PublishStep::Link))?;
        self.directory
            .sync()
            .map_err(at(PublishStep::SyncFinalName))?;
        self.final_name.synced = true;
        self.directory
            .remove_second_name(&self.temporary_name.text, &self.final_name.text, &self.file)
            .map_err(|kept| match kept {
                NotRemoved::LastName(source) => (PublishStep::CheckFinalName, source),
                NotRemoved::Failed(source) => (PublishStep::RemoveTemporaryName, source),
            })?;
        self.directory.sync().map_err(at(PublishStep::SyncRemoval))
    }

    /// The steps of [`keep`](Self::keep).
    pub fn store(&mut self) -> Result<(), Failure> {
        // The data gets to the disk first, whatever happened to its name.
        let file = self.sync_file();
        let directory = self.directory.sync();
        self.temporary_name.synced = directory.is_ok();
        file.map_err(at(PublishStep::SyncFile))?;
        directory.map_err(at(PublishStep::SyncTemporaryName))?;
        self.expect(&self.temporary_name, self.name_state(&self.temporary_name))
            .and_then(|()| match directory::link_count(&self.file)? {
                1 => Ok(()),
                _ => Err(second_name()),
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
        self.published = match &result {
            Ok(()) => Published::Yes,
            Err(error) => self.published_despite(error),
        };
        if self.published == Published::Yes {
            self.published_file = self
                .directory
                .reopen_file(&self.final_name.text, &self.file)
                .ok();
            return Ok(());
        }
        result.map_err(|error| error.source)
    }

    /// Whether the file was published although the link step reported `error`.
    ///
    /// The final name decides before the error does. A network file system can
    /// create the link, lose the answer and refuse the repeated request, so
    /// that even an error that proves something about one request says nothing
    /// about the one before it.
    fn published_despite(&self, error: &LinkError) -> Published {
        let not_linked = match self.name_state(&self.final_name) {
            NameState::ThisFile => return Published::Yes,
            // It could be this file.
            NameState::Unknown => false,
            NameState::Missing => error.refused,
            // The name can also be what stopped the link.
            NameState::OtherFile => {
                error.refused || error.source.kind() == io::ErrorKind::AlreadyExists
            }
        };
        // The file had one name before this step. If it has another one now, that
        // can be the link, moved away since.
        let only_known_names = match directory::link_count(&self.file) {
            Ok(0) => true,
            Ok(1) => self.name_state(&self.temporary_name) == NameState::ThisFile,
            _ => false,
        };
        if not_linked && only_known_names {
            Published::No
        } else {
            Published::Unclear
        }
    }

    /// Fails unless `found`, which `name` leads to, is this file.
    fn expect(&self, name: &Name, found: NameState) -> io::Result<()> {
        match found {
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

    /// Removes the file, also a complete one. Returns what may still be there.
    pub fn discard(self) -> Vec<Leftover> {
        let handles: Vec<&File> = self.handles().collect();
        self.directory.discard_file(
            &[&self.final_name.text, &self.temporary_name.text],
            &handles,
        )
    }

    /// The published file, opened by its final name.
    pub fn into_published_file(self) -> Option<File> {
        self.published_file
    }

    /// The system follows each of them if another program moves the name that
    /// it was opened by.
    fn handles(&self) -> impl Iterator<Item = &File> {
        self.published_file.iter().chain([&self.file])
    }

    /// Finds out what is true of the file now.
    fn state(&self) -> FileState {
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
            .or_else(|| self.handles().find_map(directory::location));
        FileState {
            published: self.published,
            final_name,
            temporary_name,
            data: match path {
                Some(path) => DataLocation::At(path),
                None if own.is_empty() && matches!(directory::link_count(&self.file), Ok(0)) => {
                    DataLocation::Lost
                }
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
