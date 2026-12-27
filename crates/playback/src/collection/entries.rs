use crate::{
    clip::Clip,
    file_state::{FileState, Identity},
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

/// Each can hold its metadata and its alignment in memory.
const MAX_OPEN: usize = 2;
/// Further failures are only counted.
const MAX_FAILURES: usize = 512;

const REPLACED: &str = "another file has replaced this recording. It is listed as a new one";

/// Stands for one content of one file and is never used again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RecordingId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryState {
    /// The file was not checked yet.
    Pending,
    /// The file was opened at least once. From then on the ID belongs to this
    /// content.
    Ready,
    Failed(String),
    /// The file was deleted, changed or replaced. The entry is listed only as
    /// long as the recording is open.
    Gone,
}

/// The list as the browser shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Overview {
    pub recordings: Vec<Listed>,
    pub omitted_failures: usize,
    pub directory_problem: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub id: RecordingId,
    pub path: PathBuf,
    pub state: EntryState,
    /// Stays the same if the file only gets another name. Nothing if there was no
    /// file.
    pub file_key: Option<String>,
}

/// What is at a path at one moment.
#[derive(Clone, Debug)]
pub(super) struct Found {
    path: PathBuf,
    /// Nothing if there is no file.
    file: Option<(Identity, FileState)>,
}

impl Found {
    pub(super) fn at(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        let metadata = path.metadata().ok();
        Self {
            path: path.into(),
            file: metadata.map(|m| (Identity::of(path, &m), FileState::of(&m))),
        }
    }
}

struct Entry {
    id: RecordingId,
    file: Found,
    /// Stays listed if the file disappears.
    is_explicit: bool,
    state: EntryState,
}

#[derive(Default)]
pub(super) struct Entries {
    all: Vec<Entry>,
    last_id: u64,
    selected: Option<RecordingId>,
    /// The one that was used last is at the end.
    open: Vec<(RecordingId, Arc<Clip>)>,
    pub(super) directory_problem: Option<String>,
}

impl Entries {
    /// Adds files at the end that are not listed yet, under any name.
    pub(super) fn add(&mut self, files: impl Iterator<Item = Found>, is_explicit: bool) {
        let present = self
            .all
            .iter()
            .filter(|entry| entry.state != EntryState::Gone);
        let mut paths = HashSet::new();
        let mut identities = HashSet::new();
        for entry in present {
            paths.insert(entry.file.path.clone());
            identities.extend(
                entry
                    .file
                    .file
                    .as_ref()
                    .map(|(identity, _)| identity.clone()),
            );
        }
        for file in files {
            let identity = file.file.as_ref().map(|(identity, _)| identity.clone());
            let is_new_file = identity.is_none_or(|identity| identities.insert(identity));
            if paths.insert(file.path.clone()) && is_new_file {
                let entry = self.new_entry(file, is_explicit);
                self.all.push(entry);
            }
        }
    }

    /// Takes over what a directory contains now. `complete` says that a file that
    /// was not found does not exist.
    pub(super) fn update(&mut self, found: Vec<Found>, complete: bool) {
        let by_path: HashMap<_, _> = found.iter().map(|file| (&file.path, file)).collect();
        for entry in std::mem::take(&mut self.all) {
            let listed = by_path.get(&entry.file.path).copied();
            let file = match listed {
                _ if entry.state == EntryState::Gone => None,
                // Somebody can have opened a newer file since the directory was
                // read, so a difference is looked at again.
                Some(listed) if listed.file == entry.file.file => None,
                None if !entry.is_explicit && (complete || is_deleted(&entry.file.path)) => {
                    if self.is_open(entry.id) {
                        self.all.push(gone(entry));
                    }
                    continue;
                }
                _ => Some(Found::at(&entry.file.path)),
            };
            match file {
                None => self.all.push(entry),
                Some(file) => self.push_changed(entry, file),
            }
        }
        self.add(found.into_iter(), false);
    }

    pub(super) fn path(&self, id: RecordingId) -> Option<PathBuf> {
        Some(self.entry(id)?.file.path.clone())
    }

    /// Why there is no [`path`](Self::path).
    pub(super) fn absence(&self, id: RecordingId) -> &'static str {
        if (1..=self.last_id).contains(&id.0) {
            "the file of this recording was deleted or replaced"
        } else {
            "unknown recording selection"
        }
    }

    pub(super) fn next_pending(&self) -> Option<(RecordingId, PathBuf)> {
        let mut pending = self.all.iter().filter(|e| e.state == EntryState::Pending);
        pending
            .next()
            .map(|entry| (entry.id, entry.file.path.clone()))
    }

    /// Takes over whether the file of an entry could be opened, and fails if the
    /// ID does not stand for this content. `found` is from before the attempt.
    pub(super) fn settle(
        &mut self,
        id: RecordingId,
        found: Found,
        opened: Result<FileState, String>,
    ) -> Result<(), String> {
        let before = found.file.as_ref().map(|(_, state)| *state);
        if let Some(index) = self.all.iter().position(|entry| entry.id == id)
            && self.all[index].state != EntryState::Gone
        {
            let others = self.all.split_off(index + 1);
            if let Some(entry) = self.all.pop() {
                self.push_changed(entry, found);
            }
            self.all.extend(others);
        }
        let entry = self.all.iter_mut().find(|entry| entry.id == id);
        let entry = entry.filter(|entry| entry.state != EntryState::Gone);
        match (entry, opened) {
            (Some(entry), Ok(state)) if Some(state) == before => {
                entry.state = EntryState::Ready;
                Ok(())
            }
            // It stays pending and is tried again.
            (Some(_), Ok(_)) => Err("the file changed while it was opened".into()),
            (Some(entry), Err(problem)) => {
                if entry.state != EntryState::Ready {
                    entry.state = EntryState::Failed(problem.clone());
                }
                Err(problem)
            }
            (None, Ok(_)) => Err(REPLACED.into()),
            (None, Err(problem)) => Err(problem),
        }
    }

    /// Compares an entry with the file at its path. An ID that somebody can know
    /// keeps its content, so other content gets a new one.
    fn push_changed(&mut self, mut entry: Entry, file: Found) {
        if entry.file.file == file.file {
            self.all.push(entry);
        } else if entry.state == EntryState::Ready {
            let new = self.new_entry(file, entry.is_explicit);
            if self.is_open(entry.id) {
                self.all.push(gone(entry));
            }
            self.all.push(new);
        } else {
            (entry.file, entry.state) = (file, EntryState::Pending);
            self.all.push(entry);
        }
    }

    fn new_entry(&mut self, file: Found, is_explicit: bool) -> Entry {
        self.last_id += 1;
        Entry {
            id: RecordingId(self.last_id),
            file,
            is_explicit,
            state: EntryState::Pending,
        }
    }

    fn entry(&self, id: RecordingId) -> Option<&Entry> {
        self.all.iter().find(|entry| entry.id == id)
    }

    fn is_open(&self, id: RecordingId) -> bool {
        self.open.iter().any(|(open, _)| *open == id)
    }

    /// The recording if it is open and nobody has written to it.
    pub(super) fn open_clip(&mut self, id: RecordingId) -> Option<Arc<Clip>> {
        let index = self.open.iter().position(|(open, _)| *open == id)?;
        let (_, clip) = self.open.remove(index);
        if clip.is_unchanged() {
            self.open.push((id, Arc::clone(&clip)));
            return Some(clip);
        }
        self.forget_closed();
        None
    }

    pub(super) fn keep_open(&mut self, id: RecordingId, clip: &Arc<Clip>) {
        self.open.retain(|(open, _)| *open != id);
        self.open.push((id, Arc::clone(clip)));
        while self.open.len() > MAX_OPEN {
            let mut closable = self
                .open
                .iter()
                .map(|(open, _)| Some(*open) != self.selected);
            let oldest = closable.position(|closable| closable);
            self.open.remove(oldest.unwrap_or(0));
        }
        self.forget_closed();
    }

    /// Replaces a recording by the same one with other positions if it is still
    /// open.
    pub(super) fn renew(&mut self, id: RecordingId, clip: &Arc<Clip>) {
        if let Some((_, open)) = self.open.iter_mut().find(|(open, _)| *open == id) {
            *open = Arc::clone(clip);
        }
    }

    fn forget_closed(&mut self) {
        let open: Vec<_> = self.open.iter().map(|(id, _)| *id).collect();
        self.all
            .retain(|entry| entry.state != EntryState::Gone || open.contains(&entry.id));
        self.selected = self.selected.filter(|id| open.contains(id));
    }

    pub(super) fn selected(&self) -> Option<RecordingId> {
        self.selected
    }

    pub(super) fn select(&mut self, id: RecordingId, clip: &Arc<Clip>) -> Result<(), String> {
        // It can have been closed and forgotten since it was opened.
        if self.entry(id).is_none() {
            return Err(REPLACED.into());
        }
        self.selected = Some(id);
        self.keep_open(id, clip);
        Ok(())
    }

    pub(super) fn overview(&self) -> Overview {
        let mut failures = 0;
        let listed = self.all.iter().filter(|entry| {
            let is_failure = matches!(entry.state, EntryState::Failed(_));
            failures += usize::from(is_failure);
            !is_failure || failures <= MAX_FAILURES
        });
        let recordings = listed.map(|entry| Listed {
            id: entry.id,
            path: entry.file.path.clone(),
            state: entry.state.clone(),
            file_key: entry.file.file.as_ref().map(|(_, file)| file.file_key()),
        });
        Overview {
            recordings: recordings.collect(),
            omitted_failures: failures.saturating_sub(MAX_FAILURES),
            directory_problem: self.directory_problem.clone(),
        }
    }
}

/// A file that cannot be reached at the moment can still exist.
fn is_deleted(path: &Path) -> bool {
    path.try_exists().is_ok_and(|exists| !exists)
}

fn gone(entry: Entry) -> Entry {
    Entry {
        state: EntryState::Gone,
        ..entry
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One directory below that cannot be read must not keep deleted files in the
    /// list.
    #[test]
    fn deleted_files_disappear_even_if_not_everything_could_be_searched() {
        let directory = tempfile::tempdir().unwrap();
        let paths = ["deleted.h5", "named.h5", "unread.h5"].map(|name| directory.path().join(name));
        for path in &paths {
            std::fs::write(path, "").unwrap();
        }
        let [deleted, named, unread] = &paths;
        let mut entries = Entries::default();
        entries.add([Found::at(named)].into_iter(), true);
        entries.add([deleted, unread].map(Found::at).into_iter(), false);
        std::fs::remove_file(deleted).unwrap();
        std::fs::remove_file(named).unwrap();
        entries.update(Vec::new(), false);
        let listed = entries.overview().recordings;
        let listed: Vec<_> = listed.iter().map(|listed| &listed.path).collect();
        assert_eq!(listed, [named, unread]);
    }
}
