use std::{
    collections::VecDeque,
    io::{self, PipeReader, Read},
    os::fd::OwnedFd,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread::{self, JoinHandle},
};

use rustix::{
    event::{EventfdFlags, PollFd, PollFlags, eventfd, poll},
    io::retry_on_intr,
};

/// How much of the output is kept, the latest part.
const KEPT_BYTES: usize = 64 * 1024;
/// More than a pipe can hold, so everything written before the end is read.
const LAST_BYTES: usize = 2 * 1024 * 1024;

/// What a process wrote to its standard output and standard error.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Output {
    /// Safe to show in a terminal. Everything but text and line ends is replaced.
    pub text: String,
    /// Bytes before the text that were not kept.
    pub dropped_bytes: u64,
}

/// Empties the pipe of a process for as long as it lives, so that writing never
/// blocks it.
#[derive(Debug)]
pub struct OutputReader {
    kept: Arc<Mutex<Kept>>,
    stop: Arc<OwnedFd>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Debug, Default)]
struct Kept {
    bytes: VecDeque<u8>,
    dropped: u64,
}

impl OutputReader {
    pub fn start(mut pipe: PipeReader) -> io::Result<Self> {
        let kept = Arc::<Mutex<Kept>>::default();
        let stop = Arc::new(eventfd(0, EventfdFlags::CLOEXEC)?);
        let thread = thread::Builder::new().name("camera output".to_owned());
        let thread = {
            let (kept, stop) = (Arc::clone(&kept), Arc::clone(&stop));
            thread.spawn(move || {
                // Without the pipe there is nothing more to show.
                let _ = empty(&mut pipe, &stop, &kept);
            })?
        };
        Ok(Self {
            kept,
            stop,
            thread: Some(thread),
        })
    }

    pub fn output(&self) -> Output {
        let mut kept = lock(&self.kept);
        let dropped_bytes = kept.dropped;
        let text = String::from_utf8_lossy(kept.bytes.make_contiguous());
        let unsafe_to_show = |c: char| c.is_control() && c != '\n';
        Output {
            text: text.replace(unsafe_to_show, "\u{fffd}"),
            dropped_bytes,
        }
    }

    /// Reads what is in the pipe and ends. The process has ended, but one that it
    /// started may still have the pipe.
    pub fn finish(&mut self) {
        // Cannot fail, because the counter has room for one more.
        let _ = rustix::io::write(&*self.stop, &1_u64.to_ne_bytes());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for OutputReader {
    fn drop(&mut self) {
        self.finish();
    }
}

fn empty(pipe: &mut PipeReader, stop: &OwnedFd, kept: &Mutex<Kept>) -> io::Result<()> {
    let mut buffer = [0; 16 * 1024];
    let mut last_bytes = LAST_BYTES;
    while last_bytes > 0 {
        let mut sources = [
            PollFd::new(&*pipe, PollFlags::IN),
            PollFd::new(stop, PollFlags::IN),
        ];
        retry_on_intr(|| poll(&mut sources, None))?;
        let [readable, stopped] = sources.map(|source| !source.revents().is_empty());
        if !readable {
            return Ok(());
        }
        let read = pipe.read(&mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        if stopped {
            last_bytes = last_bytes.saturating_sub(read);
        }
        let mut kept = lock(kept);
        kept.bytes.extend(&buffer[..read]);
        let excess = kept.bytes.len().saturating_sub(KEPT_BYTES);
        kept.bytes.drain(..excess);
        kept.dropped += excess as u64;
    }
    Ok(())
}

fn lock(kept: &Mutex<Kept>) -> MutexGuard<'_, Kept> {
    // Every state in between is good enough for a text.
    kept.lock().unwrap_or_else(PoisonError::into_inner)
}
