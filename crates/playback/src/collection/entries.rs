use crate::{
    clip::Clip,
    identity::{AlignmentKey, ContentKey, FileIdentity},
    publications::Run,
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

impl Entry {
    fn find(&self, here: Option<&Found>, renamed: Option<&Found>, complete: bool) -> Option<Found> {
        let same = |file: &&Found| self.recognizes(file);
        if let Some(file) = here.filter(same).or_else(|| renamed.filter(same))
            && (file.path != self.file.path || self.state == EntryState::Gone)
        {
            return Some(file.clone());
        }
        match here {
            _ if self.state == EntryState::Gone => None,
            Some(file) if file.file == self.file.file => Some(file.clone()),
            None if complete || is_deleted(&self.file.path) => None,
            // Somebody can have opened a newer file since the directory was read.
            _ => Some(Found::at(&self.file.path)),
        }
    }

    fn recognizes(&self, file: &Found) -> bool {
        self.content.is_some() && file.seems_same_as(&self.file)
    }

    /// An ID that has already shown a recording cannot take another one.
    fn refresh(&mut self, file: Option<Found>) -> Option<Found> {
        let Some(file) = file else {
            self.state = EntryState::Gone;
            return None;
        };
        if self.content.is_none() {
            if self.file.file != file.file {
                (self.file, self.state) = (file, EntryState::Pending);
            }
        } else if file.file.is_none() {
            // Remember the old file in case it comes back.
            self.state = EntryState::Failed(MOVED.into());
        } else if file.seems_same_as(&self.file) {
            // Opening it will check the content too.
            (self.file, self.state) = (file, EntryState::Ready);
        } else {
            self.state = EntryState::Gone;
            return Some(file);
        }
        None
    }
}

/// A missing path reserves its name, but no file number.
#[derive(Default)]
struct ListedFiles {
    paths: HashSet<PathBuf>,
    identities: HashSet<FileIdentity>,
}

impl ListedFiles {
    fn insert(&mut self, file: &Found) -> bool {
        self.paths.insert(file.path.clone())
            && file
                .identity()
                .is_none_or(|id| self.identities.insert(id.clone()))
    }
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
    /// Published IDs are permanent. No directory search or automatic file
    /// checking runs alongside recording. A reader opens the file on demand.
    pub(super) fn include_publications(&mut self, run: &Run) {
        let range = run.range();
        let first = *range.start();
        let last = *range.end();
        if last != self.last_id {
            self.all.retain(|entry| entry.id.0 >= first);
            self.open.retain(|(id, _)| id.0 >= first);
            self.selected = self.selected.filter(|id| id.0 >= first);
            for number in first.max(self.last_id + 1)..=last {
                let id = RecordingId(number);
                let Some(path) = run.path(id) else { continue };
                self.all.push(Entry {
                    id,
                    content: None,
                    alignment: None,
                    file: Found { path, file: None },
                    state: EntryState::Ready,
                });
            }
            self.last_id = last;
        }
        self.directory_problem = run.warning();
    }

    /// Keep a single open recording in the recorder, including during selection.
    pub(super) fn forget_open(&mut self) {
        self.open.clear();
    }

    pub(super) fn checked_publication(
        &mut self,
        id: RecordingId,
        opened: &Result<Arc<Clip>, String>,
    ) {
        let Some(entry) = self.all.iter_mut().find(|entry| entry.id == id) else {
            return;
        };
        match opened {
            Ok(clip) => {
                entry.state = EntryState::Ready;
                self.keep_open(id, clip);
            }
            Err(problem) => entry.state = EntryState::Failed(problem.clone()),
        }
    }

    /// Builds the initial list from the command line and then the directory.
    pub(super) fn add(&mut self, files: impl Iterator<Item = Found>) {
        let mut listed = ListedFiles::default();
        for entry in &self.all {
            listed.insert(&entry.file);
        }
        self.append(files, &mut listed);
    }

    fn append(&mut self, files: impl Iterator<Item = Found>, listed: &mut ListedFiles) {
        for file in files.filter(|file| listed.insert(file)) {
            let entry = self.new_entry(file);
            self.all.push(entry);
        }
    }

    /// Takes over the named paths and what the directory contains now.
    /// A complete search also tells which paths no longer exist.
    pub(super) fn update(&mut self, found: Vec<Found>, complete: bool) {
        let mut listed = ListedFiles::default();
        let files = self.match_files(&found, complete, &mut listed);
        for (mut entry, file) in std::mem::take(&mut self.all).into_iter().zip(files) {
            let replacement = entry.refresh(file);
            self.all.push(entry);
            if let Some(file) = replacement {
                let new = self.new_entry(file);
                self.all.push(new);
            }
        }
        self.forget_closed();
        let new = found.into_iter().filter(|file| file.file.is_some());
        self.append(new, &mut listed);
    }

    /// Match known recordings before reusing paths. A recording may have moved
    /// over another one, and somebody may already have opened its new name.
    fn match_files(
        &self,
        found: &[Found],
        complete: bool,
        listed: &mut ListedFiles,
    ) -> Vec<Option<Found>> {
        let by_path: HashMap<_, _> = found.iter().map(|file| (&file.path, file)).collect();
        let by_identity = found
            .iter()
            .filter_map(|file| Some((file.identity()?, file)));
        let by_identity: HashMap<_, _> = by_identity.collect();

        let mut files = Vec::with_capacity(self.all.len());
        for entry in &self.all {
            let here = by_path.get(&entry.file.path).copied();
            let identity = entry.file.identity();
            let renamed = identity.and_then(|id| by_identity.get(id).copied());
            files.push(entry.find(here, renamed, complete));
        }

        // Give the oldest matching ID first choice, without changing list order.
        let mut choices: Vec<_> = self.all.iter().zip(&mut files).collect();
        choices.sort_unstable_by_key(|(entry, file)| {
            let known = file.as_ref().is_some_and(|file| entry.recognizes(file));
            (!known, entry.id)
        });
        for (_, file) in choices {
            if file.as_ref().is_some_and(|file| !listed.insert(file)) {
                *file = None;
            }
        }
        files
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
        let replaced = || match &opened {
            Ok(_) => REPLACED.into(),
            Err(problem) => problem.clone(),
        };
        let index = self
            .all
            .iter()
            .position(|entry| entry.id == id && entry.state != EntryState::Gone);
        let index = index.ok_or_else(replaced)?;
        if let Some(file) = self.all[index].refresh(Some(found)) {
            let new = self.new_entry(file);
            self.all.insert(index + 1, new);
            self.forget_closed();
            return Err(replaced());
        }
        let entry = &mut self.all[index];
        match opened {
            Ok((state, content)) if Some(state) == before => {
                entry.state = EntryState::Ready;
                let known = entry.content.replace(content);
                if known.is_none_or(|known| known == content) {
                    return Ok(());
                }
                // Somebody wrote to the file and hid it.
                self.last_id += 1;
                entry.id = RecordingId(self.last_id);
                entry.alignment = None;
                self.close(id);
                Err(REPLACED.into())
            }
            // It stays pending and is tried again.
            Ok(_) => Err("the file changed while it was opened".into()),
            Err(_) if before.is_none() && entry.content.is_some() => Err(MOVED.into()),
            Err(problem) => {
                if entry.state != EntryState::Ready {
                    entry.state = EntryState::Failed(problem.clone());
                }
                Err(problem)
            }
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
