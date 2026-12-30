//! Reads a recording back and compares it with the segment in memory.
//!
//! What the writer may get wrong is not used here: not its library, its
//! filters, the places of its chunks, nor its idea of which value belongs
//! where. The file is read by [`Recording`], and by [`stored`] for the columns
//! that a reader of recordings has no use for.

mod images;
mod metadata;
mod stored;

use std::{fmt, num::NonZeroUsize, path::Path, time::Instant};

use cam_recorder_recording::{CompletionState, Recording};

use crate::{Failure, content::Content};

pub(crate) struct Verification {
    pub elapsed_ns: u64,
    pub helpers: usize,
}

/// Fails unless the file says exactly what the segment does, and nothing else.
pub(crate) fn verify(
    path: &Path,
    content: &Content,
    state: CompletionState,
    threads: NonZeroUsize,
) -> Result<Verification, Failure> {
    let started = Instant::now();
    let helpers = compare(path, content, state, threads)
        .map_err(|error| format!("recording verification failed: {error}"))?;
    Ok(Verification {
        elapsed_ns: started.elapsed().as_nanos() as u64,
        helpers,
    })
}

fn compare(
    path: &Path,
    content: &Content,
    state: CompletionState,
    threads: NonZeroUsize,
) -> Result<usize, Failure> {
    let recording = Recording::open_intact(path)?;
    // An invalid segment can contradict itself, and its recording then has to
    // do so as well.
    if content.outcome.is_valid()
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
