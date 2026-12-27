//! Changes to a recording that is written already.
//!
//! The library changes a file in many places. If the disk is full or the process
//! ends between two of them, nobody can read the images any more. So the library
//! only gets a copy in memory that lacks the images. What the change adds is
//! written behind the end of the file first, where nothing leads to it. Then the
//! file gets its new end, and after that the pages that are different.
//!
//! A kill does not stop the system within a page. So a change that needs only
//! one page has either happened or not. One that needs more is refused before
//! anything is written. The functions in the module above are made so that one is
//! enough. For that, the reason why a capture ended early has to be short.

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

/// Changes everything but the bytes in `images` with `edit`. If that fails or
/// changes more than one page, the file is as before, unless the disk itself
/// fails at the end.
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

    let library_end = declared_end(&copy)?;
    // Unused bytes at the end do no harm, so it never moves back.
    let new_end = library_end.max(end);
    let mut different = Vec::new();
    for (part, before) in parts.iter().zip(&mut before) {
        let mut after = read(&copy, &(part.start..part.end.min(library_end)))?;
        if part.contains(&PLACE_OF_END) {
            // It is written on its own.
            let place = (PLACE_OF_END - part.start) as usize;
            for bytes in [&mut *before, &mut after] {
                bytes[place..place + 8].copy_from_slice(&new_end.to_le_bytes());
            }
        }
        different.extend(changed_pages(part.start, before, &after));
    }
    if different.len() > 1 {
        let count = different.len();
        return Err(format!(
            "{count} pages of the file would have to change, and a kill between them could \
             make it unreadable"
        )
        .into());
    }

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
    for (place, bytes) in different {
        overwrite(&bytes, place)?;
    }
    if new_end < length {
        file.set_len(new_end)?;
    }
    Ok(())
}

/// The bytes from the first to the last different one in each page, with their
/// places in the file. Both parts begin at `start`, and `after` can be shorter.
fn changed_pages(start: u64, before: &[u8], after: &[u8]) -> Vec<(u64, Vec<u8>)> {
    let end = start + after.len() as u64;
    let pages = (start / PAGE..end.div_ceil(PAGE)).filter_map(|number| {
        let page = (number * PAGE).max(start)..((number + 1) * PAGE).min(end);
        let inside = (page.start - start) as usize..(page.end - start) as usize;
        let (before, after) = (&before[inside.clone()], &after[inside]);
        if before == after {
            return None;
        }
        let mut different = (0..after.len()).filter(|&place| before[place] != after[place]);
        let first = different.next()?;
        let last = different.next_back().unwrap_or(first);
        Some((page.start + first as u64, after[first..=last].to_vec()))
    });
    pages.collect()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{hdf5::Value, probe::Production};

    #[test]
    fn a_change_of_two_pages_is_refused_and_changes_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("file.h5");
        let file = hdf5::File::create(&path).unwrap();
        for name in ["/one", "/two"] {
            let text = "a".repeat(PAGE as usize);
            let group = file.create_group(name).unwrap();
            group.set("short", Value::Integer(1)).unwrap();
            group.set("long", Value::Text(&text)).unwrap();
        }
        file.close().unwrap();
        let before = fs::read(&path).unwrap();
        let changed = change(&path, &(0..0), Start::AtTheEnd, &Production, |file| {
            for name in ["/one", "/two"] {
                file.group(name)?.replace("short", Value::Integer(2))?;
            }
            Ok(())
        });
        let error = changed.unwrap_err().to_string();
        assert!(error.contains("pages of the file"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn each_page_has_its_own_range() {
        let before = vec![0; 3 * PAGE as usize];
        let mut after = before.clone();
        // The first page of the file ends after 96 bytes of this part.
        for place in [90, 95, 96, 100] {
            after[place] = 1;
        }
        let start = PAGE - 96;
        let expected = vec![
            (start + 90, vec![1, 0, 0, 0, 0, 1]),
            (PAGE, vec![1, 0, 0, 0, 1]),
        ];
        assert_eq!(changed_pages(start, &before, &after), expected);
        assert_eq!(changed_pages(start, &before, &after[..96]), expected[..1]);
        assert_eq!(changed_pages(start, &after, &after), []);
    }
}
