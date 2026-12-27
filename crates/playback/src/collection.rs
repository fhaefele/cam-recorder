//! The recordings that can be chosen, and the ones that are open.

mod entries;
mod search;

use crate::{
    clip::{self, Clip},
    labels::labels,
    listing::Directory,
    publications::Run,
};
use entries::{Entries, Found};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc},
    thread,
};

pub use entries::{EntryState, Listed, Overview, RecordingId};

/// Failures that are named if nothing can be shown at all.
const MAX_REPORTED: usize = 8;
/// Recordings that are opened at the start to find one that can be aligned after
/// another one could be shown.
const MAX_FURTHER: usize = 16;

/// Where the recordings come from.
#[derive(Clone, Debug, Default)]
pub struct Sources {
    /// Listed first and in this order.
    pub files: Vec<PathBuf>,
    pub directory: Option<Directory>,
    /// Look for changes in the directory again and again.
    pub watch: bool,
}

/// The recordings of the command line and of a directory.
///
/// Looking for new files and checking them happens on a thread of its own, so
/// that no request waits for it, and only while somebody asks for the
/// [list](Self::overview).
pub struct Collection {
    /// Tells this collection from the one of an earlier program.
    id: Arc<str>,
    watch: bool,
    entries: Arc<Mutex<Entries>>,
    /// Held while a recording is opened, because that can take much memory. A
    /// recording that is open already does not wait for it.
    opening: Mutex<()>,
    source: Source,
}

enum Source {
    Files(mpsc::SyncSender<()>),
    Run(Arc<Run>),
}

impl Collection {
    /// Lists the recordings and selects the first one that can be shown. Fails if
    /// there is none, unless new ones are awaited.
    pub fn open(sources: Sources) -> Result<Self, String> {
        let mut entries = Entries::default();
        entries.add(sources.files.iter().map(Found::at));
        if let Some(directory) = &sources.directory {
            let listing = directory.list();
            entries.directory_problem = listing.problem;
            entries.add(listing.files.iter().map(Found::at));
        }
        let (wake, woken) = mpsc::sync_channel(1);
        let collection = Self {
            id: new_id().into(),
            watch: sources.watch,
            entries: Arc::new(Mutex::new(entries)),
            opening: Mutex::new(()),
            source: Source::Files(wake),
        };
        if let Err(problem) = collection.select_first()
            && !sources.watch
        {
            return Err(problem);
        }
        let entries = Arc::clone(&collection.entries);
        thread::Builder::new()
            .name("find recordings".into())
            .spawn(move || search::run(&entries, &sources, &woken))
            .map_err(|error| format!("cannot start a thread: {error}"))?;
        Ok(collection)
    }

    pub(crate) fn published(run: Arc<Run>) -> Self {
        Self {
            id: new_id().into(),
            watch: true,
            entries: Arc::default(),
            opening: Mutex::new(()),
            source: Source::Run(run),
        }
    }

    pub(crate) fn run(&self) -> Option<&Arc<Run>> {
        match &self.source {
            Source::Run(run) => Some(run),
            Source::Files(_) => None,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn watch(&self) -> bool {
        self.watch
    }

    /// The list as far as it is known, and a reason to look for changes.
    pub fn overview(&self) -> Overview {
        match &self.source {
            Source::Files(wake) => {
                // This fails only if the thread has a reason already.
                let _ = wake.try_send(());
            }
            Source::Run(run) => lock(&self.entries).include_publications(run),
        }
        lock(&self.entries).overview()
    }

    /// The recording for a browser that does not ask for a certain one.
    pub fn selected(&self) -> Option<RecordingId> {
        lock(&self.entries).selected()
    }

    /// If this fails, the selection stays as it is. Otherwise the recording stays
    /// open until another one is selected.
    pub fn select(&self, id: RecordingId) -> Result<Arc<Clip>, String> {
        let clip = self.clip_with_log(id)?;
        lock(&self.entries).select(id, &clip)?;
        Ok(clip)
    }

    /// Like [`clip`](Self::clip), but looks for the log of the session again if
    /// the images could not be aligned without it. A log that is being written
    /// changes all the time, so this is not for every image.
    pub fn clip_with_log(&self, id: RecordingId) -> Result<Arc<Clip>, String> {
        let clip = self.clip(id)?;
        if self.run().is_some() {
            return Ok(clip);
        }
        let path = lock(&self.entries).path(id);
        let Some(path) = path.filter(|path| clip.has_new_log(path)) else {
            return Ok(clip);
        };
        self.align_with_log(id, &clip, &path)
    }

    fn align_with_log(
        &self,
        id: RecordingId,
        clip: &Clip,
        path: &Path,
    ) -> Result<Arc<Clip>, String> {
        let _opening = self.opening.lock().unwrap_or_else(PoisonError::into_inner);
        let clip = Arc::new(clip.with_new_log(path)?);
        let mut entries = lock(&self.entries);
        entries.align(id, clip.alignment())?;
        entries.renew(id, &clip);
        Ok(clip)
    }

    /// The recording with this ID, and never another one that has its name now. It
    /// stays open only if there is room for it, so that this closes no other one.
    pub fn clip(&self, id: RecordingId) -> Result<Arc<Clip>, String> {
        if let Some(run) = self.run() {
            lock(&self.entries).include_publications(run);
        }
        let open_clip = || lock(&self.entries).open_clip(id);
        if let Some(clip) = open_clip().filter(|clip| clip.is_untouched()) {
            return Ok(clip);
        }
        let _opening = self.opening.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(run) = self.run() {
            // The browser sees exactly one version of a published file. Even
            // a replacement before the first visit cannot get a new ID.
            lock(&self.entries).forget_open();
            let opened = run.clip(Arc::clone(&self.id), id).map(Arc::new);
            lock(&self.entries).checked_publication(id, &opened);
            return opened;
        }
        // Another request can have opened it in the meantime.
        if let Some(clip) = open_clip() {
            if clip.is_untouched() {
                return Ok(clip);
            }
            if let Some(same) = clip.again().map(Arc::new) {
                lock(&self.entries).renew(id, &same);
                return Ok(same);
            }
            lock(&self.entries).close(id);
        }
        let path = {
            let entries = lock(&self.entries);
            entries.path(id).ok_or_else(|| entries.absence(id))?
        };
        // From before the attempt, so that a change during it is noticed.
        let found = Found::at(&path);
        let origin = (Arc::clone(&self.id), id);
        let opened = clip::check(&path).and_then(|checked| Clip::new(checked, &path, origin));
        let clip = opened.map(Arc::new);
        let file = clip.as_ref().map(|clip| (clip.file(), clip.content()));
        let file = file.map_err(String::clone);
        let mut entries = lock(&self.entries);
        entries.settle(id, found, file)?;
        let clip = clip?;
        entries.align(id, clip.alignment())?;
        entries.keep_if_room(id, &clip);
        Ok(clip)
    }

    /// Keeps a recording open whose images are wanted, in place of the one that was
    /// not used for the longest time.
    pub fn keep_open(&self, id: RecordingId, clip: &Arc<Clip>) {
        let (collection, recording) = &clip.origin;
        if Arc::ptr_eq(collection, &self.id) && *recording == id {
            lock(&self.entries).keep_open(id, clip);
        }
    }

    /// What tells this recording from all others in the list.
    pub(crate) fn label(&self, id: RecordingId) -> Option<String> {
        let listed = lock(&self.entries).overview().recordings;
        let path = &listed.iter().find(|listed| listed.id == id)?.path;
        labels(listed.iter().map(|listed| &*listed.path)).remove(&**path)
    }

    fn select_first(&self) -> Result<(), String> {
        let candidates = lock(&self.entries).overview().recordings;
        let mut problems = Vec::new();
        let mut second_choice: Option<(usize, RecordingId, Arc<Clip>)> = None;
        for (index, Listed { id, path, .. }) in candidates.into_iter().enumerate() {
            let found = second_choice.as_ref().map(|(found, ..)| *found);
            if found.is_some_and(|found| index > found + MAX_FURTHER) {
                break;
            }
            match self.clip(id) {
                Ok(clip) if clip.usual_order().is_some() => {
                    return lock(&self.entries).select(id, &clip);
                }
                Ok(clip) => second_choice = second_choice.or(Some((index, id, clip))),
                Err(problem) => problems.push(format!("{}: {problem}", path.display())),
            }
        }
        if let Some((_, id, clip)) = second_choice {
            return lock(&self.entries).select(id, &clip);
        }
        problems.extend(lock(&self.entries).directory_problem.clone());
        if problems.is_empty() {
            return Err("no completed HDF5 recordings found".into());
        }
        let others = problems.len().saturating_sub(MAX_REPORTED);
        problems.truncate(MAX_REPORTED);
        if others > 0 {
            problems.push(format!("and {others} more"));
        }
        Err(problems.join("; "))
    }
}

/// Every change of the entries is complete before anything can panic.
fn lock(entries: &Mutex<Entries>) -> MutexGuard<'_, Entries> {
    entries.lock().unwrap_or_else(PoisonError::into_inner)
}

fn new_id() -> String {
    let now = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
    format!("{:x}-{:x}", now.as_nanos(), std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[cfg(unix)]
    #[test]
    fn a_link_added_while_aligning_does_not_use_up_the_new_log() {
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../recording/tests/data");
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a.h5");
        std::fs::copy(data.join("valid.h5"), &path).unwrap();
        let collection = Collection::open(Sources {
            files: vec![path.clone()],
            ..Sources::default()
        })
        .unwrap();
        let id = collection.selected().unwrap();
        let clip = collection.clip(id).unwrap();
        std::fs::write(path.with_file_name("runtime.jsonl"), "").unwrap();
        assert!(clip.has_new_log(&path));

        // Between noticing the log and reading the transfer times.
        let link = path.with_file_name("link.h5");
        let start = std::time::Instant::now();
        while clip.is_untouched() {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::fs::hard_link(&path, &link).unwrap();
            std::fs::remove_file(&link).unwrap();
            thread::sleep(Duration::from_millis(1));
        }
        assert!(collection.align_with_log(id, &clip, &path).is_err());
        assert!(collection.clip(id).unwrap().has_new_log(&path));
        assert!(!collection.select(id).unwrap().has_new_log(&path));
    }

    /// Opening a large recording takes long enough to be seen.
    #[test]
    fn an_open_recording_is_played_while_another_one_is_opened() {
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../recording/tests/data");
        let collection = Collection::open(Sources {
            files: vec![data.join("valid.h5")],
            ..Sources::default()
        });
        let collection = collection.unwrap();
        let id = collection.selected().unwrap();
        let collection = &collection;
        let opening = collection.opening.lock().unwrap();
        thread::scope(|scope| {
            let (send, played) = mpsc::channel();
            scope.spawn(move || {
                let clips = [collection.clip(id), collection.clip_with_log(id)];
                let _ = send.send(clips.iter().all(Result::is_ok));
            });
            let played = played.recv_timeout(Duration::from_secs(5));
            drop(opening);
            assert_eq!(played, Ok(true));
        });
    }
}
