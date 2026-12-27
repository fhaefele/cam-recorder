//! Changes to a recording that is written already.
//!
//! The library changes a file in many places. If the disk is full or the process
//! ends between two of them, nobody can read the images any more. So the library
//! only gets a copy in memory that lacks the images. What the change adds is
//! written behind the end of the file first, where nothing leads to it. Then the
//! file gets its new end, and after that the pages that are different.
//!
//! A kill does not stop the system within a page. So a change that needs only
//! one page has either happened or not. The functions in the module above that
//! change a compared recording need only one, however long the texts are.

use std::{
    fs::{self, OpenOptions},
    io,
    ops::Range,
    os::unix::fs::FileExt as _,
    path::Path,
};

use rustix::fs::{MemfdFlags, memfd_create};

use crate::{
    Failure, hdf5,
    probe::{Probe, Step},
};

/// More than twice what a reader accepts besides the images and their index.
const MAX_COPIED_BYTES: u64 = 160 << 20;
/// The smallest one of all systems.
pub(crate) const PAGE: u64 = 4096;
/// Where the first block of a file says its end. This is the layout of version
/// 0, which `hdf5::File::create` asks for.
const PLACE_OF_END: u64 = 40;

/// Where the library may put what a change adds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Start {
    AtTheEnd,
    /// So that the first 4 KiB can later be changed together.
    OnANewPage,
}

/// Changes everything but the bytes in `images` with `edit`. If that fails, the
/// file is as before, unless the disk itself fails at the end.
pub(super) fn change(
    path: &Path,
    images: &Range<u64>,
    start: Start,
    probe: &dyn Probe,
    edit: impl FnOnce(&hdf5::File) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    let length = file.metadata()?.len();
    let end = declared_end(&file)?;
    let parts = parts_to_copy(images, end, length)?;

    // It has no name, so the system frees it even if the process is killed.
    let copy = fs::File::from(memfd_create("recording", MemfdFlags::CLOEXEC)?);
    let mut before = Vec::new();
    for part in &parts {
        let bytes = read(&file, part)?;
        copy.write_all_at(&bytes, part.start)?;
        before.push(bytes);
    }
    let start = match start {
        Start::AtTheEnd => end,
        Start::OnANewPage => end.next_multiple_of(PAGE),
    };
    copy.set_len(start)?;
    copy.write_all_at(&start.to_le_bytes(), PLACE_OF_END)?;
    probe.reached(Step::Copied)?;
    let library = hdf5::File::open(&copy)?;
    edit(&library)?;
    library.close()?;

    let new_end = declared_end(&copy)?;
    let added = read(&copy, &(end..new_end))?;
    let make_room = || {
        if !added.is_empty() {
            file.write_all_at(&added, end)?;
            file.sync_data()?;
        }
        probe.reached(Step::RoomMade)
    };
    if let Err(error) = make_room() {
        // What is left behind the declared end does no harm.
        let _ = file.set_len(length);
        return Err(format!("cannot make room for a change of the file: {error}").into());
    }

    let overwrite = |bytes: &[u8], place| {
        probe.reached(Step::Overwriting)?;
        file.write_all_at(bytes, place)?;
        file.sync_data()
    };
    if new_end > end {
        // Readers refuse what is behind the end, so it moves before anything
        // leads there.
        overwrite(&new_end.to_le_bytes(), PLACE_OF_END)?;
    }
    // The beginning leads to everything else, so it comes last.
    for (part, before) in parts.iter().zip(&before).rev() {
        let after = read(&copy, &(part.start..part.end.min(new_end)))?;
        for page in pages(part.start..part.start + after.len() as u64).rev() {
            let inside = (page.start - part.start) as usize..(page.end - part.start) as usize;
            let (before, after) = (&before[inside.clone()], &after[inside]);
            let pairs = || before.iter().zip(after);
            let first = pairs().position(|(before, after)| before != after);
            let last = pairs().rposition(|(before, after)| before != after);
            if let (Some(first), Some(last)) = (first, last) {
                overwrite(&after[first..=last], page.start + first as u64)?;
            }
        }
    }
    if new_end < length {
        file.set_len(new_end)?;
    }
    Ok(())
}

/// The parts of `range` in each page.
fn pages(range: Range<u64>) -> impl DoubleEndedIterator<Item = Range<u64>> {
    let numbers = range.start / PAGE..range.end.div_ceil(PAGE);
    numbers
        .map(move |number| (number * PAGE).max(range.start)..((number + 1) * PAGE).min(range.end))
}

/// Everything but the images up to the declared `end`. What is behind it was
/// written before a failure, and nothing in the file leads there.
///
/// The file may be damaged. So an end that cannot be right is refused before
/// anything is read, and the limit is the same for every number of images.
fn parts_to_copy(images: &Range<u64>, end: u64, length: u64) -> Result<[Range<u64>; 2], Failure> {
    // Images that were not finished have no end.
    let is_finished = images.end != u64::MAX;
    let least = if is_finished {
        images.end
    } else {
        images.start
    };
    if !(least..=length).contains(&end) {
        return Err(format!("the file has {length} bytes and says {end}").into());
    }
    let parts = [0..images.start, images.end.min(end)..end];
    let bytes: u64 = parts.iter().map(|part| part.end - part.start).sum();
    if bytes > MAX_COPIED_BYTES {
        return Err(format!("{bytes} bytes besides the images are too many to change").into());
    }
    Ok(parts)
}

fn read(file: &fs::File, part: &Range<u64>) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; part.end.saturating_sub(part.start) as usize];
    file.read_exact_at(&mut bytes, part.start)?;
    Ok(bytes)
}

/// Where the file ends according to its first block.
fn declared_end(file: &fs::File) -> Result<u64, Failure> {
    let mut start = [0; 9];
    file.read_exact_at(&mut start, 0)?;
    if start != *b"\x89HDF\r\n\x1a\n\0" {
        return Err("the file has no beginning that is known".into());
    }
    let mut end = [0; 8];
    file.read_exact_at(&mut end, PLACE_OF_END)?;
    Ok(u64::from_le_bytes(end))
}
