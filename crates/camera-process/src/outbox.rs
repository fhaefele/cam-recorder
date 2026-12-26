use std::{
    collections::VecDeque,
    io, mem,
    os::unix::net::UnixStream,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        mpsc::{SyncSender, sync_channel},
    },
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{ExitReason, FromCameras, encode, send_all};
use rustix::io::Errno;

use crate::{alarm::Alarm, spawn};

/// How long the recorder may leave messages unread.
///
/// It has to be longer than an honest pause. A disk can stall for some seconds
/// when it frees space or wakes up, and so can a computer that runs out of
/// memory. Images are lost long before this limit, when all slots of the pool and
/// the buffers of the driver are full. But the recorder can still end the session
/// itself then. After the limit the hardware runs for nobody.
pub const READING_LIMIT: Duration = Duration::from_secs(10);
/// Bounds the memory if the recorder sends requests and does not read the
/// answers. The cameras cannot send so many within the time limit.
const MOST_WAITING: usize = 1 << 16;
/// Messages that wait are sent together up to this size.
const BATCH_BYTES: usize = 64 * 1024;

/// Sends messages without ever waiting for the recorder.
///
/// The threads that serve the hardware must not stop because the recorder is
/// slow. The watch ends the process if [`Reading::has_stopped`].
#[derive(Clone, Debug)]
pub struct Outbox {
    queue: Arc<Queue>,
    alarm: Arc<Alarm>,
}

#[derive(Debug, Default)]
struct Queue {
    waiting: Mutex<Waiting>,
    added: Condvar,
}

#[derive(Debug, Default)]
struct Waiting {
    items: VecDeque<Item>,
    /// When the first message was added that the thread is sending now.
    sending_since: Option<Instant>,
}

#[derive(Debug)]
struct Item {
    added: Instant,
    content: Content,
}

#[derive(Debug)]
enum Content {
    Message(Vec<u8>),
    Flush(SyncSender<()>),
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, Waiting> {
        // Every change is complete before anything can panic.
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for messages, and takes as many as are sent together.
    fn take(&self, batch: &mut Vec<u8>) -> Option<SyncSender<()>> {
        let mut waiting = self.lock();
        waiting.sending_since = None;
        while waiting.items.is_empty() {
            let woken = self.added.wait(waiting);
            waiting = woken.unwrap_or_else(PoisonError::into_inner);
        }
        waiting.sending_since = waiting.items.front().map(|item| item.added);
        while batch.len() < BATCH_BYTES {
            match waiting.items.pop_front()?.content {
                Content::Message(bytes) => batch.extend(bytes),
                Content::Flush(done) => return Some(done),
            }
        }
        None
    }
}

impl Outbox {
    pub fn start(socket: UnixStream, alarm: Arc<Alarm>) -> io::Result<Self> {
        let out = Self {
            queue: Arc::default(),
            alarm,
        };
        let sender = out.clone();
        spawn("send messages", move || {
            let mut batch = Vec::new();
            loop {
                let flushed = sender.queue.take(&mut batch);
                if send_all(&socket, &batch).is_err() {
                    return sender.alarm.raise(ExitReason::RecorderGone);
                }
                batch.clear();
                if let Some(done) = flushed {
                    let _ = done.send(());
                }
            }
        })?;
        Ok(out)
    }

    pub fn send(&self, message: FromCameras) {
        match encode(message) {
            Ok(bytes) => self.put(Content::Message(bytes)),
            Err(error) => self.alarm.raise_with(ExitReason::Panicked, error),
        }
    }

    fn put(&self, content: Content) {
        let mut waiting = self.queue.lock();
        if waiting.items.len() >= MOST_WAITING {
            drop(waiting);
            return self.alarm.raise(ExitReason::RecorderNotReading);
        }
        waiting.items.push_back(Item {
            added: Instant::now(),
            content,
        });
        self.queue.added.notify_one();
    }

    /// Waits until everything was handed to the system, which delivers it even if
    /// this process ends.
    pub fn flush(&self, limit: Duration) {
        let (done, is_done) = sync_channel(1);
        self.put(Content::Flush(done));
        let _ = is_done.recv_timeout(limit);
    }

    /// The age of the oldest message that the system has not taken yet.
    fn oldest(&self) -> Duration {
        let waiting = self.queue.lock();
        let first = waiting.items.front().map(|item| item.added);
        let oldest = waiting.sending_since.or(first);
        oldest.map_or(Duration::ZERO, |added| added.elapsed())
    }
}

/// Notices a recorder that lives but does not read.
///
/// The system takes messages for the recorder until its buffer is full, which can
/// last many minutes when few are sent. So what it still holds counts as well: if
/// that has not become less for [`READING_LIMIT`], the oldest part is at least as
/// old.
#[derive(Debug)]
pub struct Reading {
    unread: usize,
    read_at: Instant,
}

impl Default for Reading {
    fn default() -> Self {
        Self {
            unread: 0,
            read_at: Instant::now(),
        }
    }
}

impl Reading {
    /// Has to be called several times per second.
    pub fn has_stopped(&mut self, socket: &UnixStream, out: &Outbox) -> bool {
        // If the system does not tell, the messages here are enough to judge.
        let unread = unread(socket).unwrap_or(0);
        let before = mem::replace(&mut self.unread, unread);
        if unread == 0 || unread < before {
            self.read_at = Instant::now();
        }
        self.read_at.elapsed() > READING_LIMIT || out.oldest() > READING_LIMIT
    }
}

/// What the other end has not read, in bytes including those of the system.
fn unread(socket: &UnixStream) -> Result<usize, Errno> {
    use std::os::fd::AsRawFd;
    let mut bytes: libc::c_int = 0;
    // SAFETY: The descriptor is open, and the call writes one number to the
    // pointer.
    let result = unsafe { libc::ioctl(socket.as_raw_fd(), libc::TIOCOUTQ, &raw mut bytes) };
    if result == 0 {
        Ok(bytes.unsigned_abs() as usize)
    } else {
        Err(Errno::NOTTY)
    }
}
