use std::{
    borrow::Cow,
    collections::VecDeque,
    io::{self, PipeReader},
    ops::Range,
    os::fd::OwnedFd,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread::{self, JoinHandle},
    time::Duration,
};

use cam_recorder_camera_protocol::MonotonicNanos;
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
    /// End offsets in the sanitized text, with the time of the pipe read.
    batches: Vec<(MonotonicNanos, usize)>,
    taken: Option<MonotonicNanos>,
}

impl Output {
    /// The two seconds before the fault, allowing another quarter second
    /// to drain the pipe. Without an earlier fault, use the time of this
    /// snapshot, before a separate cleanup can delay the report.
    /// Reads within 100 ms of the first read in a batch share its time,
    /// so a window boundary can differ by up to 100 ms.
    ///
    /// If release or process exit also failed, include its window once.
    /// Return one text so the same terminal line limits apply to both.
    pub fn recent(&self, fault: Option<MonotonicNanos>, failed_exit: bool) -> Cow<'_, str> {
        let Some(at) = fault.or(self.taken) else {
            return Cow::Borrowed(&self.text);
        };
        let text = |span: Range<usize>| self.text.get(span).unwrap_or_default();
        let Some(end) = self.taken.filter(|time| failed_exit && *time != at) else {
            return Cow::Borrowed(text(self.window(at)));
        };
        let first = self.window(at.min(end));
        let last = self.window(at.max(end));
        if first.end >= last.start {
            return Cow::Borrowed(text(first.start..last.end));
        }
        let (early, late) = (text(first), text(last));
        if early.is_empty() || late.is_empty() {
            return Cow::Borrowed(if early.is_empty() { late } else { early });
        }
        // At least one byte was skipped. Never splice two lines together.
        let separator = if early.ends_with('\n') { "" } else { "\n" };
        Cow::Owned(format!("{early}{separator}{late}"))
    }

    fn window(&self, at: MonotonicNanos) -> Range<usize> {
        let old = self
            .batches
            .partition_point(|&(time, _)| at.since(time) > Duration::from_secs(2));
        let through = self
            .batches
            .partition_point(|&(time, _)| time.since(at) <= Duration::from_millis(250));
        let offset = |end: usize| end.checked_sub(1).map_or(0, |i| self.batches[i].1);
        offset(old)..offset(through)
    }
}

/// Empties the pipe of a process for as long as it lives, so that writing never
/// blocks it.
#[derive(Debug)]
pub struct OutputReader {
    pipe: Arc<PipeReader>,
    kept: Arc<Mutex<Kept>>,
    stop: Arc<OwnedFd>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Clone, Debug, Default)]
struct Kept {
    bytes: VecDeque<u8>,
    dropped: u64,
    /// End offsets in the original byte stream. One entry per retained
    /// byte at worst, even if the process writes one byte at a time.
    batches: VecDeque<(MonotonicNanos, u64)>,
}

impl Kept {
    fn append(&mut self, bytes: &[u8], at: MonotonicNanos) {
        self.bytes.extend(bytes);
        let excess = self.bytes.len().saturating_sub(KEPT_BYTES);
        self.bytes.drain(..excess);
        self.dropped += excess as u64;
        while self
            .batches
            .front()
            .is_some_and(|&(_, end)| end <= self.dropped)
        {
            self.batches.pop_front();
        }
        let end = self.dropped + self.bytes.len() as u64;
        if let Some((start, previous)) = self.batches.back_mut()
            && at.since(*start) < Duration::from_millis(100)
        {
            *previous = end;
        } else {
            self.batches.push_back((at, end));
        }
    }

    fn output(mut self, taken: MonotonicNanos) -> Output {
        // A pipe read can split a character. Decode the entire tail and
        // translate the byte offsets as invalid or control bytes expand.
        let mut text = String::with_capacity(self.bytes.len());
        let mut batches = Vec::with_capacity(self.batches.len());
        let mut offset = self.dropped;
        let mut push = |c: char, length: usize| {
            text.push(if c.is_control() && c != '\n' {
                char::REPLACEMENT_CHARACTER
            } else {
                c
            });
            offset += length as u64;
            while let Some(&(time, end)) = self.batches.front()
                && end <= offset
            {
                batches.push((time, text.len()));
                self.batches.pop_front();
            }
        };
        for part in self.bytes.make_contiguous().utf8_chunks() {
            for c in part.valid().chars() {
                push(c, c.len_utf8());
            }
            if !part.invalid().is_empty() {
                push(char::REPLACEMENT_CHARACTER, part.invalid().len());
            }
        }
        Output {
            text,
            dropped_bytes: self.dropped,
            batches,
            taken: Some(taken),
        }
    }
}

impl OutputReader {
    pub fn start(pipe: PipeReader) -> io::Result<Self> {
        // A snapshot can empty the pipe after the thread polls it. Neither
        // reader may wait for more data while holding the history lock.
        rustix::io::ioctl_fionbio(&pipe, true)?;
        let pipe = Arc::new(pipe);
        let kept = Arc::<Mutex<Kept>>::default();
        let stop = Arc::new(eventfd(0, EventfdFlags::CLOEXEC)?);
        let thread = thread::Builder::new().name("camera output".to_owned());
        let thread = {
            let pipe = Arc::clone(&pipe);
            let (kept, stop) = (Arc::clone(&kept), Arc::clone(&stop));
            thread.spawn(move || {
                // Without the pipe there is nothing more to show.
                let _ = empty(&pipe, &stop, &kept);
            })?
        };
        Ok(Self {
            pipe,
            kept,
            stop,
            thread: Some(thread),
        })
    }

    pub fn output(&self) -> Output {
        // Do not hold up the drain while preparing a terminal message.
        let kept = lock(&self.kept).clone();
        kept.output(MonotonicNanos::now())
    }

    /// The answer arrives on a different socket. Include everything already
    /// written to the output pipe before starting a fresh history.
    pub fn take_output(&self) -> Output {
        let mut kept = lock(&self.kept);
        let mut remaining = LAST_BYTES;
        while remaining > 0 {
            let Ok(read) = read_batch(&self.pipe, &mut kept) else {
                break;
            };
            if read == 0 {
                break;
            }
            remaining = remaining.saturating_sub(read);
        }
        let history = std::mem::take(&mut *kept);
        drop(kept);
        history.output(MonotonicNanos::now())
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

// Keep the read and append together so a snapshot cannot split them.
fn read_batch(pipe: &PipeReader, kept: &mut Kept) -> rustix::io::Result<usize> {
    let mut buffer = [0; 16 * 1024];
    let read = retry_on_intr(|| rustix::io::read(pipe, &mut buffer[..]))?;
    if read > 0 {
        kept.append(&buffer[..read], MonotonicNanos::now());
    }
    Ok(read)
}

fn empty(pipe: &PipeReader, stop: &OwnedFd, kept: &Mutex<Kept>) -> io::Result<()> {
    let mut last_bytes = LAST_BYTES;
    while last_bytes > 0 {
        let mut sources = [
            PollFd::new(pipe, PollFlags::IN),
            PollFd::new(stop, PollFlags::IN),
        ];
        retry_on_intr(|| poll(&mut sources, None))?;
        let [readable, stopped] = sources.map(|source| !source.revents().is_empty());
        if !readable {
            return Ok(());
        }
        match read_batch(pipe, &mut lock(kept)) {
            Ok(0) => return Ok(()),
            Ok(read) if stopped => last_bytes = last_bytes.saturating_sub(read),
            Ok(_) | Err(rustix::io::Errno::AGAIN) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn lock(kept: &Mutex<Kept>) -> MutexGuard<'_, Kept> {
    // Every state in between is good enough for a text.
    kept.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taking_output_separates_two_steps_even_before_the_reader_runs() {
        use std::io::Write;

        let (pipe, mut writer) = io::pipe().unwrap();
        let mut reader = OutputReader::start(pipe).unwrap();
        writer.write_all(b"survey\n").unwrap();
        assert_eq!(reader.take_output().text, "survey\n");
        assert!(reader.take_output().text.is_empty());
        writer.write_all(b"open\n").unwrap();
        drop(writer);
        reader.finish();
        let output = reader.output();
        assert_eq!(output.text, "open\n");
        assert_eq!(output.recent(None, false), "open\n");
    }

    const fn second(value: u64) -> MonotonicNanos {
        MonotonicNanos(value * 1_000_000_000)
    }

    #[test]
    fn recent_camera_output_uses_fault_time_even_after_slow_cleanup() {
        let mut kept = Kept::default();
        kept.append(b"startup\n", second(1));
        kept.append(b"warning\n", second(9));
        kept.append(b"error\n", MonotonicNanos(10_100_000_000));
        kept.append(b"cleanup\n", second(19));
        let output = kept.output(second(20));

        assert_eq!(output.recent(Some(second(10)), false), "warning\nerror\n");
        assert_eq!(output.recent(None, false), "cleanup\n");
        assert_eq!(output.text, "startup\nwarning\nerror\ncleanup\n");
    }

    #[test]
    fn recent_camera_output_separates_distinct_failures_and_merges_overlaps() {
        let mut kept = Kept::default();
        kept.append(b"capture", second(1));
        kept.append(b"\nother\n", second(4));
        kept.append(b"release\n", second(8));
        let output = kept.output(second(9));
        assert_eq!(output.recent(Some(second(1)), true), "capture\nrelease\n");
        assert_eq!(output.recent(Some(second(8)), true), "release\n");
    }

    #[test]
    fn recent_camera_output_respects_character_boundaries_after_sanitizing() {
        let mut kept = Kept::default();
        kept.append(b"\t\xff\xc3", second(1));
        kept.append(b"\xa9\n\x1berror\n", second(4));
        let output = kept.output(second(5));

        assert_eq!(output.text, "\u{fffd}\u{fffd}é\n\u{fffd}error\n");
        assert_eq!(output.recent(None, false), "\n\u{fffd}error\n");
    }

    #[test]
    fn recent_camera_output_keeps_the_same_byte_limit_under_a_flood() {
        let mut kept = Kept::default();
        for _ in 0..KEPT_BYTES {
            kept.append(b"x", second(1));
        }
        kept.append(b"error\n", second(4));
        assert_eq!(kept.batches.len(), 2);
        let output = kept.output(second(5));

        assert_eq!(output.dropped_bytes, 6);
        assert_eq!(output.text.len(), KEPT_BYTES);
        assert_eq!(output.recent(None, false), "error\n");
    }
}
