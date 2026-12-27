//! Small changes to a recording that is written already.
//!
//! The library changes a file piece by piece. If the disk is full or the process
//! ends between two of them, nobody can read the images any more. So the library
//! only gets a copy in memory that lacks the images. The file first gets what the
//! change adds behind its end, where it harms nobody, and only then the few bytes
//! that are different.

use std::{
    fs::{self, OpenOptions},
    io,
    ops::Range,
    os::unix::fs::FileExt as _,
    path::Path,
};

use tempfile::NamedTempFile;

use crate::{
    Failure, hdf5,
    probe::{Probe, Step},
};

/// Changes everything but the bytes in `images` with `edit`. If that fails, the
/// file is as before, unless the disk itself fails at the end.
pub(super) fn change(
    path: &Path,
    images: &Range<u64>,
    probe: &dyn Probe,
    edit: impl FnOnce(&hdf5::File) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    let length = file.metadata()?.len();
    let declared = declared_end(&file)?;
    let images = images.start.min(declared)..images.end.min(declared);
    let parts = [0..images.start, images.end..length];

    let (copy, name) = in_memory()?.into_parts();
    copy.set_len(length)?;
    let mut before = Vec::new();
    for part in &parts {
        let bytes = read(&file, part)?;
        copy.write_all_at(&bytes, part.start)?;
        before.push(bytes);
    }
    let library = hdf5::File::open(&name)?;
    drop(name);
    edit(&library)?;
    library.close()?;

    let new_length = copy.metadata()?.len();
    let mut different = Vec::new();
    // The end comes first, because the beginning leads to it.
    for (part, before) in parts.iter().zip(&before).rev() {
        let mut after = read(&copy, &(part.start..part.end.min(new_length)))?;
        let pairs = || before.iter().zip(&after);
        let Some(first) = pairs().position(|(before, after)| before != after) else {
            continue;
        };
        let last = pairs().rposition(|(before, after)| before != after);
        after.truncate(last.map_or(0, |last| last + 1));
        different.push((part.start + first as u64, after.split_off(first)));
    }

    let added = read(&copy, &(length..new_length))?;
    let make_room = || {
        file.write_all_at(&added, length)?;
        file.sync_data()?;
        probe.reached(Step::RoomMade)
    };
    if let Err(error) = make_room() {
        // What is left behind the end that the file declares does no harm.
        let _ = file.set_len(length);
        return Err(format!("cannot make room for a change of the file: {error}").into());
    }
    for (place, bytes) in &different {
        file.write_all_at(bytes, *place)?;
    }
    file.sync_data()?;
    if new_length < length {
        file.set_len(new_length)?;
    }
    Ok(())
}

/// The library needs a name, so this cannot be a file without one.
fn in_memory() -> io::Result<NamedTempFile> {
    NamedTempFile::new_in("/dev/shm").or_else(|_| NamedTempFile::new())
}

fn read(file: &fs::File, part: &Range<u64>) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; part.end.saturating_sub(part.start) as usize];
    file.read_exact_at(&mut bytes, part.start)?;
    Ok(bytes)
}

/// Where the file ends according to its first block. After a failure it can be
/// longer.
fn declared_end(file: &fs::File) -> Result<u64, Failure> {
    // The layout of version 0, which `hdf5::File::create` asks for.
    const PLACE: u64 = 40;
    let mut start = [0; 9];
    file.read_exact_at(&mut start, 0)?;
    if start != *b"\x89HDF\r\n\x1a\n\0" {
        return Err("the file has no beginning that is known".into());
    }
    let mut end = [0; 8];
    file.read_exact_at(&mut end, PLACE)?;
    Ok(u64::from_le_bytes(end))
}
