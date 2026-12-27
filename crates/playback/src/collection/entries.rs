use crate::{
    clip::Clip,
    identity::{AlignmentKey, ContentKey, FileIdentity},
};
use cam_recorder_recording::FileState;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

/// Each can hold its metadata and its alignment in memory.
const MAX_OPEN: usize = 2;
/// Further failures are only counted.
const MAX_FAILURES: usize = 512;

const MOVED: &str = "the file of this recording was deleted, moved or renamed";
const REPLACED: &str = "another file has replaced this recording. It is listed as a new one";
const REALIGNED: &str = "the images of this recording belong together differently since the log of its session changed. It is listed as a new one";

/// Stands for one content of one file with one alignment and is never used again.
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
    /// The file was deleted, moved away, changed or replaced. The entry is listed
    /// only as long as the recording is open.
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
}

/// What is at a path at one moment.
#[derive(Clone, Debug)]
pub(super) struct Found {
    path: PathBuf,
    /// Nothing if there is no file.
    file: Option<(FileIdentity, FileState)>,
}

impl Found {
    pub(super) fn at(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        let metadata = path.metadata().ok();
        Self {
            path: path.into(),
            file: metadata.map(|m| (FileIdentity::of(path, &m), FileState::of(&m))),
        }
    }

    fn identity(&self) -> Option<&FileIdentity> {
        self.file.as_ref().map(|(identity, _)| identity)
    }

    /// Whether this seems to be the same file, perhaps with another name.
    fn seems_same_as(&self, before: &Self) -> bool {
        match (&self.file, &before.file) {
            (Some((identity, state)), Some((identity_before, before))) => {
                identity == identity_before && (state == before || state.seems_renamed_from(before))
            }
            _ => false,
        }
    }
}

struct Entry {
    id: RecordingId,
    /// What the ID stands for since the file could be opened for the first time.
    content: Option<ContentKey>,
    /// The only one that the ID had so far. It can come later, with the log.
    alignment: Option<AlignmentKey>,
    file: Found,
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
    pub(super) fn add(&mut self, files: impl Iterator<Item = Found>) {
        let present = self
            .all
            .iter()
            .filter(|entry| entry.state != EntryState::Gone);
        let mut paths = HashSet::new();
        let mut identities = HashSet::new();
        for entry in present {
            paths.insert(entry.file.path.clone());
            identities.extend(entry.file.identity().cloned());
        }
        for file in files {
            let identity = file.identity().cloned();
            let is_new_file = identity.is_none_or(|identity| identities.insert(identity));
            if paths.insert(file.path.clone()) && is_new_file {
                let entry = self.new_entry(file);
                self.all.push(entry);
            }
        }
    }

    /// Takes over the named paths and what the directory contains now.
    /// A complete search also tells which paths no longer exist.
    pub(super) fn update(&mut self, found: Vec<Found>, complete: bool) {
        let by_path: HashMap<_, _> = found.iter().map(|file| (&file.path, file)).collect();
        let by_identity = found
            .iter()
            .filter_map(|file| Some((file.identity()?, file)));
        let by_identity: HashMap<_, _> = by_identity.collect();
        let mut replacements = Vec::new();
        for mut entry in std::mem::take(&mut self.all) {
            let listed = by_path.get(&entry.file.path).copied();
            let is_same =
                |file: &&Found| entry.content.is_some() && file.seems_same_as(&entry.file);
            let named = || by_identity.get(entry.file.identity()?).copied();
            if let Some(same) = listed.filter(is_same).or_else(|| named().filter(is_same))
                && (same.path != entry.file.path || entry.state == EntryState::Gone)
            {
                (entry.file, entry.state) = (same.clone(), EntryState::Ready);
                self.all.push(entry);
                continue;
            }
            let file = match listed {
                _ if entry.state == EntryState::Gone => {
                    self.all.push(entry);
                    continue;
                }
                // Somebody can have opened a newer file since the directory was
                // read, so a difference is looked at again.
                Some(listed) if listed.file == entry.file.file => listed.clone(),
                None if complete || is_deleted(&entry.file.path) => {
                    if self.is_open(entry.id) {
                        self.all.push(gone(entry));
                    }
                    continue;
                }
                _ => Found::at(&entry.file.path),
            };
            replacements.extend(self.push_changed(entry, file));
        }
        // A replacement may itself be a recording that moved. Give all
        // recordings their new names before assigning any new IDs.
        let new = found.into_iter().filter(|file| file.file.is_some());
        self.add(replacements.into_iter().chain(new));
    }

    pub(super) fn path(&self, id: RecordingId) -> Option<PathBuf> {
        Some(self.entry(id)?.file.path.clone())
    }

    /// Why there is no [`path`](Self::path).
    pub(super) fn absence(&self, id: RecordingId) -> &'static str {
        if (1..=self.last_id).contains(&id.0) {
            "the file of this recording was deleted, moved or replaced"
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
        opened: Result<(FileState, ContentKey), String>,
    ) -> Result<(), String> {
        let before = found.file.as_ref().map(|(_, state)| *state);
        let has_file = before.is_some();
        if let Some(index) = self.all.iter().position(|entry| entry.id == id)
            && self.all[index].state != EntryState::Gone
        {
            let others = self.all.split_off(index + 1);
            if let Some(entry) = self.all.pop()
                && let Some(file) = self.push_changed(entry, found)
            {
                let new = self.new_entry(file);
                self.all.push(new);
            }
            self.all.extend(others);
            if self.selected == Some(id) && self.entry(id).is_none() {
                self.selected = None;
            }
        }
        let next_id = RecordingId(self.last_id + 1);
        let entry = self.all.iter_mut().find(|entry| entry.id == id);
        let entry = entry.filter(|entry| entry.state != EntryState::Gone);
        match (entry, opened) {
            (Some(entry), Ok((state, content))) if Some(state) == before => {
                entry.state = EntryState::Ready;
                let known = entry.content.replace(content);
                if known.is_none_or(|known| known == content) {
                    return Ok(());
                }
                // Somebody wrote to the file and hid it.
                (entry.id, self.last_id) = (next_id, next_id.0);
                entry.alignment = None;
                self.close(id);
                Err(REPLACED.into())
            }
            // It stays pending and is tried again.
            (Some(_), Ok(_)) => Err("the file changed while it was opened".into()),
            (Some(entry), Err(_)) if !has_file && entry.content.is_some() => Err(MOVED.into()),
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

    /// Fails if somebody can know other positions of the images by this ID. Then
    /// the recording gets a new one.
    pub(super) fn align(
        &mut self,
        id: RecordingId,
        alignment: Option<AlignmentKey>,
    ) -> Result<(), String> {
        let entry = self.all.iter_mut().find(|entry| entry.id == id);
        let (Some(entry), Some(alignment)) = (entry, alignment) else {
            return Ok(());
        };
        let known = entry.alignment.replace(alignment);
        if known.is_none_or(|known| known == alignment) {
            return Ok(());
        }
        self.last_id += 1;
        entry.id = RecordingId(self.last_id);
        self.close(id);
        Err(REALIGNED.into())
    }

    /// Compares an entry with the file at its path. An ID that somebody can know
    /// keeps its content. Returns any replacement to be listed separately.
    fn push_changed(&mut self, mut entry: Entry, file: Found) -> Option<Found> {
        if entry.content.is_none() {
            if entry.file.file != file.file {
                (entry.file, entry.state) = (file, EntryState::Pending);
            }
        } else if file.file.is_none() {
            // It can come back or be out of reach for a moment only.
            entry.state = EntryState::Failed(MOVED.into());
        } else if file.seems_same_as(&entry.file) {
            // If the content is another one, opening it shows that.
            (entry.file, entry.state) = (file, EntryState::Ready);
        } else {
            if self.is_open(entry.id) {
                self.all.push(gone(entry));
            }
            return Some(file);
        }
        self.all.push(entry);
        None
    }

    fn new_entry(&mut self, file: Found) -> Entry {
        self.last_id += 1;
        Entry {
            id: RecordingId(self.last_id),
            content: None,
            alignment: None,
            file,
            state: EntryState::Pending,
        }
    }

    fn entry(&self, id: RecordingId) -> Option<&Entry> {
        self.all.iter().find(|entry| entry.id == id)
    }

    fn is_open(&self, id: RecordingId) -> bool {
        self.open.iter().any(|(open, _)| *open == id)
    }

    /// The recording if it is open. Its file can have changed.
    pub(super) fn open_clip(&self, id: RecordingId) -> Option<Arc<Clip>> {
        let mut open = self.open.iter();
        open.find(|(open, _)| *open == id)
            .map(|(_, clip)| Arc::clone(clip))
    }

    pub(super) fn close(&mut self, id: RecordingId) {
        self.open.retain(|(open, _)| *open != id);
        self.forget_closed();
    }

    pub(super) fn keep_if_room(&mut self, id: RecordingId, clip: &Arc<Clip>) {
        if self.open.len() < MAX_OPEN {
            self.keep_open(id, clip);
        }
    }

    /// Does nothing if the recording was closed and forgotten since it was opened.
    /// If it is open already, that copy stays, because it can have been renewed,
    /// unless only the other one is aligned.
    pub(super) fn keep_open(&mut self, id: RecordingId, clip: &Arc<Clip>) {
        if self.entry(id).is_none() {
            return;
        }
        let open = self.open.iter().position(|(open, _)| *open == id);
        let kept = open.map(|index| self.open.remove(index));
        let kept =
            kept.filter(|(_, open)| open.usual_order().is_some() || clip.usual_order().is_none());
        self.open
            .push(kept.unwrap_or_else(|| (id, Arc::clone(clip))));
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

    /// Replaces a recording by the same one if it is still open.
    pub(super) fn renew(&mut self, id: RecordingId, clip: &Arc<Clip>) {
        if let Some((_, open)) = self.open.iter_mut().find(|(open, _)| *open == id) {
            *open = Arc::clone(clip);
        }
    }

    fn forget_closed(&mut self) {
        let open: Vec<_> = self.open.iter().map(|(id, _)| *id).collect();
        self.all
            .retain(|entry| entry.state != EntryState::Gone || open.contains(&entry.id));
        self.selected = self.selected.filter(|id| self.entry(*id).is_some());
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
        entries.add([Found::at(named)].into_iter());
        entries.add([deleted, unread].map(Found::at).into_iter());
        std::fs::remove_file(deleted).unwrap();
        std::fs::remove_file(named).unwrap();
        entries.update(vec![Found::at(named)], false);
        let listed = entries.overview().recordings;
        let listed: Vec<_> = listed.iter().map(|listed| &listed.path).collect();
        assert_eq!(listed, [named, unread]);
    }
}
