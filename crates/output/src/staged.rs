//! Writing under a temporary name and publishing without overwriting.

use std::{fs::File, io, path::PathBuf, sync::Arc};

use rustix::fs::OFlags;

use crate::{
    directory::{self, Directory, Leftover, NameState, NotCreated, NotRemoved},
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

pub(crate) type Failure = (PublishStep, io::Error);

fn at(step: PublishStep) -> impl FnOnce(io::Error) -> Failure {
    move |error| (step, error)
}

/// A file that was not stored as it should be.
#[derive(Debug)]
pub(crate) struct NotStored {
    pub step: PublishStep,
    pub source: io::Error,
    pub state: FileState,
    /// Where the directory of the file is, if the system knows a path to it.
    pub directory: Option<PathBuf>,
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
        result.map_err(|failure| self.not_stored(failure))?;
        let (state, directory) = self.state();
        self.confirm(goal, &state).map_err(|source| NotStored {
            step: PublishStep::Confirm,
            source,
            state,
            directory,
        })
    }

    pub fn not_stored(&self, (step, source): Failure) -> NotStored {
        let (state, directory) = self.state();
        NotStored {
            step,
            source,
            state,
            directory,
        }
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
            DataLocation::At(path) if path.ends_with(&name.text) => Ok(path.clone()),
            DataLocation::At(_) => Err(directory::replaced(&name.text)),
            DataLocation::Unknown | DataLocation::Lost => {
                Err(io::Error::other("the system gives no path for it"))
            }
        }
    }

    /// The steps of [`publish`](Self::publish).
    pub fn give_final_name(&mut self) -> Result<(), Failure> {
        self.store()?;
        self.link()?;
        self.settle()
    }

    /// The steps after [`link`](Self::link).
    pub fn settle(&mut self) -> Result<(), Failure> {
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

    /// Gives the file its final name. This is one system call and does not wait
    /// for the data.
    pub fn link(&mut self) -> Result<(), Failure> {
        // From here on nobody may write to the file, whatever happens. A server
        // can create the link, lose the answer and refuse the repeated request,
        // and somebody can open the finished recording and move its name away
        // in between. Neither an error nor any name proves that this was not so.
        self.published = Published::Failed;
        let result = self.directory.link(&self.file, &self.final_name.text);
        if result.is_err() && self.name_state(&self.final_name) != NameState::ThisFile {
            return result.map_err(at(PublishStep::Link));
        }
        self.published = Published::Yes;
        self.published_file = self
            .directory
            .reopen_file(&self.final_name.text, &self.file)
            .ok();
        Ok(())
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

    /// Finds out what is true of the file now and where its directory is.
    fn state(&self) -> (FileState, Option<PathBuf>) {
        // Another program can move a name or the directory between two looks. The
        // path then leads elsewhere, and only a new look tells what is true.
        for _ in 0..3 {
            if let (state, directory, true) = self.look() {
                return (state, directory);
            }
        }
        let (mut state, directory, goes_together) = self.look();
        if !goes_together {
            // Nothing that was seen of the names can be relied on.
            state.final_name = NameState::Unknown;
            state.temporary_name = NameState::Unknown;
            if state.durability == Durability::Synced {
                state.durability = Durability::NotSynced;
            }
        }
        (state, directory)
    }

    /// Looks at everything once. The last value tells whether it goes together.
    fn look(&self) -> (FileState, Option<PathBuf>, bool) {
        let final_name = self.name_state(&self.final_name);
        let temporary_name = self.name_state(&self.temporary_name);
        // Asked after the names, because the directory can move meanwhile and
        // another one take its place.
        let directory = self.directory.location();
        let mut own = Vec::new();
        if temporary_name == NameState::ThisFile {
            own.push(&self.temporary_name);
        }
        if final_name == NameState::ThisFile {
            own.push(&self.final_name);
        }
        // The name that the recorder gave the file last comes first.
        if self.published == Published::Yes {
            own.reverse();
        }
        let named = own
            .first()
            .and_then(|name| Some(directory.as_ref()?.join(&name.text)));
        let is_moving = own.first().is_some_and(|name| {
            let followed = named
                .as_ref()
                .map(|path| directory::leads_to(path, &self.file));
            match followed {
                Some(Ok(leads_here)) => !leads_here,
                // This process cannot follow the path or does not know it, but the
                // directory is open.
                Some(Err(_)) | None => self.name_state(name) != NameState::ThisFile,
            }
        });
        let path = named
            .filter(|_| !is_moving)
            .or_else(|| self.handles().find_map(directory::location));
        // The system can give a name that did not lead to the file just now.
        let is_new = |name: &Name, found| {
            let own = directory
                .as_ref()
                .map(|directory| directory.join(&name.text));
            found != NameState::ThisFile && own.is_some() && own == path
        };
        let goes_together = !is_moving
            && !is_new(&self.final_name, final_name)
            && !is_new(&self.temporary_name, temporary_name);
        let state = FileState {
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
        };
        (state, directory, goes_together)
    }
}
