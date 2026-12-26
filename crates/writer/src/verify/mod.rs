//! Reads a recording back and compares it with the segment in memory.
//!
//! What the writer may get wrong is not used here: not its library, its
//! filters, the places of its chunks, nor its idea of which value belongs
//! where. The file is read by [`Recording`], and by [`stored`] for the columns
//! that a reader of recordings has no use for.

mod images;
mod metadata;
mod stored;

use std::{fmt, num::NonZeroUsize, path::Path};

use cam_recorder_recording::{CompletionState, Recording};

use crate::{Failure, content::Content};

/// Fails unless the file says exactly what the segment does, and nothing else.
pub(crate) fn verify(
    path: &Path,
    content: &Content,
    state: CompletionState,
    threads: NonZeroUsize,
) -> Result<(), Failure> {
    compare(path, content, state, threads)
        .map_err(|error| format!("recording verification failed: {error}").into())
}

fn compare(
    path: &Path,
    content: &Content,
    state: CompletionState,
    threads: NonZeroUsize,
) -> Result<(), Failure> {
    let recording = Recording::open(path)?;
    // An invalid segment can contradict itself, and its recording then has to
    // do so as well.
    if content.segment.outcome.is_valid()
        && let Some(finding) = recording.findings().errors().next()
    {
        return Err(finding.to_string().into());
    }
    if recording.contents().completion_state() != Some(state) {
        return Err("the completion state is wrong".into());
    }
    metadata::compare(path, content, recording.contents())?;
    images::compare(&recording, content, threads)
}

fn differs(what: impl fmt::Display) -> Failure {
    format!("{what} differs from the captured segment").into()
}
