//! Finding and checking recordings beside the requests of the browser.

use super::{
    Sources,
    entries::{Entries, Found},
    lock,
};
use crate::clip;
use std::{
    sync::{Mutex, mpsc},
    time::{Duration, Instant},
};

/// Time without reading the directory, however long reading it takes.
const PAUSE: Duration = Duration::from_secs(1);
/// Time for checking files, after which the directory has its turn again.
const CHECKING: Duration = Duration::from_millis(500);

/// Does some work for every message until nobody can send one.
pub(super) fn run(entries: &Mutex<Entries>, sources: &Sources, wake: &mpsc::Receiver<()>) {
    let watched = sources.directory.as_ref().filter(|_| sources.watch);
    let mut last_search: Option<Instant> = None;
    while wake.recv().is_ok() {
        if let Some(directory) = watched
            && last_search.is_none_or(|last| last.elapsed() >= PAUSE)
        {
            let listing = directory.list();
            // The command line names paths, even after their files have moved
            // into the directory. Look beside those paths for the session logs.
            let paths = sources.files.iter().chain(&listing.files);
            let found = paths.map(Found::at).collect();
            let mut entries = lock(entries);
            entries.update(found, listing.problem.is_none());
            entries.directory_problem = listing.problem;
            last_search = Some(Instant::now());
        }
        let end = Instant::now() + CHECKING;
        while Instant::now() < end && check_next(entries) {}
    }
}

fn check_next(entries: &Mutex<Entries>) -> bool {
    let Some((id, path)) = lock(entries).next_pending() else {
        return false;
    };
    let found = Found::at(&path);
    let opened = clip::check(&path).map(|checked| (checked.file(), checked.content));
    // The entry keeps the reason if this fails.
    let _ = lock(entries).settle(id, found, opened);
    true
}
