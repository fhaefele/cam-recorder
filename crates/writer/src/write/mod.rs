//! Stores a segment in an HDF5 file.

mod change;
mod chunk;
mod images;
mod metadata;

use std::{fs, num::NonZeroUsize, ops::Range, path::Path};

use crate::{
    Failure,
    content::Content,
    hdf5::{File, Value},
    probe::{Probe, Step},
};

/// Replaces the contents of an existing file by the recording of a segment. The
/// file says of itself that it is incomplete.
///
/// Also after a failure, `images` says where the file has nothing but images and
/// their index. The other functions here need that.
pub(crate) fn write(
    path: &Path,
    content: &Content,
    threads: NonZeroUsize,
    probe: &dyn Probe,
    images: &mut Range<u64>,
) -> Result<(), Failure> {
    *images = 0..0;
    let file = File::create(path)?;
    let datasets = metadata::write_metadata(&file, content)?;
    file.flush()?;
    *images = fs::metadata(path)?.len()..u64::MAX;
    probe.reached(Step::MetadataWritten)?;
    images::write_images(content, &file, &datasets, threads, probe)?;
    for dataset in datasets {
        dataset.close()?;
    }
    file.close()?;
    images.end = fs::metadata(path)?.len();
    Ok(probe.reached(Step::Written)?)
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
    change::change(path, images, probe, |file| {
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
    change::change(path, images, probe, |file| {
        let recording = file.group(metadata::RECORDING)?;
        Ok(recording.replace("completion_state", Value::Text(state.as_str()))?)
    })
}
