//! Stores a segment in an HDF5 file.

mod change;
mod chunk;
mod images;
mod metadata;
#[cfg(target_os = "linux")]
mod writeback;

#[cfg(test)]
pub(crate) use change::PAGE;
pub(crate) use images::{CHUNK_ROWS, ImageTiming};

use std::{fs, num::NonZeroUsize, ops::Range, path::Path, time::Instant};

use change::{Start, change};

use crate::{
    Failure,
    content::Content,
    hdf5::{File, Value},
    probe::{Probe, Step},
};

/// Replaces the contents of an existing file by the recording of a segment. The
/// file says of itself that it is incomplete.
///
/// After a failure `spare` is given back to the disk before the library ends the
/// file, so that the images so far can be found also if the disk is full.
///
/// Also then, `images` says where the file has nothing but images and
/// their index. The other functions here need that.
pub(crate) fn write(
    path: &Path,
    content: &Content,
    threads: NonZeroUsize,
    probe: &dyn Probe,
    images: &mut Range<u64>,
    spare: Option<fs::File>,
) -> Result<ImageTiming, Failure> {
    *images = 0..0;
    let file = File::create(path)?;
    let datasets = metadata::write_metadata(&file, content)?;
    // What was declared last is dropped first.
    let spare = spare;
    file.flush()?;
    *images = fs::metadata(path)?.len()..u64::MAX;
    probe.reached(Step::MetadataWritten)?;
    let started = Instant::now();
    let write = |flushed: &mut dyn FnMut(usize) -> std::io::Result<()>| {
        images::write_images(content, &file, &datasets, threads, probe, flushed)
    };
    #[cfg(target_os = "linux")]
    let mut timing = writeback::during(path, probe, write)?;
    #[cfg(not(target_os = "linux"))]
    let mut timing = write(&mut |_| Ok(()))?;
    timing.stage_ns = started.elapsed().as_nanos() as u64;
    drop(spare);
    for dataset in datasets {
        dataset.close()?;
    }
    file.close()?;
    images.end = fs::metadata(path)?.len();
    probe.reached(Step::Written)?;
    Ok(timing)
}

/// What a recording says about its own publication.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CompletionState {
    Incomplete,
    Complete,
    VerificationFailed,
}

impl CompletionState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Incomplete => "incomplete",
            Self::Complete => "complete",
            Self::VerificationFailed => "verification_failed",
        }
    }
}

/// Makes the recording of a segment say another outcome. It is incomplete again.
pub(crate) fn replace_outcome(
    path: &Path,
    images: &Range<u64>,
    content: &Content,
    probe: &dyn Probe,
) -> Result<(), Failure> {
    change(path, images, Start::OnANewPage, probe, |file| {
        metadata::replace_outcome(file, content)
    })
}

/// Changes the completion state of a recording and nothing else.
pub(crate) fn mark(
    path: &Path,
    images: &Range<u64>,
    state: CompletionState,
    probe: &dyn Probe,
) -> Result<(), Failure> {
    change(path, images, Start::AtTheEnd, probe, |file| {
        let recording = file.group(metadata::RECORDING)?;
        Ok(recording.replace("completion_state", Value::Text(state.as_str()))?)
    })
}
