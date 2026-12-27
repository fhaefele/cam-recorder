//! Finding and checking recordings beside the requests of the browser.

use super::{
    entries::{Entries, Found},
    lock,
};
use crate::{clip, listing::Directory};
use std::{
    sync::{Mutex, mpsc},
    time::{Duration, Instant},
};

/// Time without reading the directory, however long reading it takes.
const PAUSE: Duration = Duration::from_secs(1);
/// Time for checking files, after which the directory has its turn again.
const CHECKING: Duration = Duration::from_millis(500);

/// Does some work for every message until nobody can send one.
pub(super) fn run(
    entries: &Mutex<Entries>,
    watched: Option<&Directory>,
    wake: &mpsc::Receiver<()>,
) {
    let mut last_search: Option<Instant> = None;
    while wake.recv().is_ok() {
        if let Some(directory) = watched
            && last_search.is_none_or(|last| last.elapsed() >= PAUSE)
        {
            search(entries, directory);
            last_search = Some(Instant::now());
        }
        let end = Instant::now() + CHECKING;
        while Instant::now() < end && check_next(entries) {}
    }
}

fn search(entries: &Mutex<Entries>, directory: &Directory) {
    let listing = directory.list();
    let found = listing.files.iter().map(Found::at).collect();
    let mut entries = lock(entries);
    entries.update(found, listing.problem.is_none());
    entries.directory_problem = listing.problem;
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
