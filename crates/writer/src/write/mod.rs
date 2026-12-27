//! Stores a segment in an HDF5 file.

mod chunk;
mod images;
mod metadata;

use std::{num::NonZeroUsize, path::Path};

use crate::{
    Failure,
    content::Content,
    hdf5::{File, Value},
    probe::{Probe, Step},
};

/// Replaces the contents of an existing file by the recording of a segment. The
/// file says of itself that it is incomplete.
pub(crate) fn write(
    path: &Path,
    content: &Content,
    threads: NonZeroUsize,
    probe: &dyn Probe,
) -> Result<(), Failure> {
    let file = File::create(path)?;
    let datasets = metadata::write_metadata(&file, content)?;
    file.flush()?;
    probe.reached(Step::MetadataWritten)?;
    images::write_images(content, &file, &datasets, threads, probe)?;
    for images in datasets {
        images.close()?;
    }
    file.close()?;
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
pub(crate) fn replace_outcome(path: &Path, content: &Content) -> Result<(), Failure> {
    let file = File::open(path)?;
    metadata::replace_outcome(&file, content)?;
    Ok(file.close()?)
}

/// Changes the completion state of a recording and nothing else.
pub(crate) fn mark(path: &Path, state: CompletionState) -> Result<(), Failure> {
    let file = File::open(path)?;
    let recording = file.group(metadata::RECORDING)?;
    recording.replace("completion_state", Value::Text(state.as_str()))?;
    drop(recording);
    Ok(file.close()?)
}
