use std::{
    collections::VecDeque,
    io,
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        mpsc::{RecvTimeoutError, SyncSender, sync_channel},
    },
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{ExitReason, FromCameras, encode, send_all};
use rustix::net::sockopt;

use crate::{alarm::Alarm, contact::Contact, spawn};

/// How long the recorder may be silent or leave messages unread.
///
/// It has to be longer than an honest pause. A disk can stall for some seconds
/// when it frees space or wakes up, and so can a computer that runs out of
/// memory. Images are lost long before this limit, when all slots of the pool and
/// the buffers of the driver are full. But the recorder can still end the session
/// itself then. After the limit the hardware runs for nobody.
pub const READING_LIMIT: Duration = Duration::from_secs(10);
/// Bounds the memory. The cameras cannot send so many within the time limit.
const MOST_WAITING: usize = 1 << 16;
/// How often a wait for the last messages looks whether the process has to end.
const CHECK_INTERVAL: Duration = Duration::from_millis(5);
/// Messages that wait are sent together up to this size.
const BATCH_BYTES: usize = 64 * 1024;
/// The share of the socket's buffer that unread messages may take before
/// [`Outbox::is_crowded`]. The rest is for messages that must not be lost.
const CROWDED_SHARE: usize = 4;
/// How long a message may be in this process before [`Outbox::is_crowded`]. The thread
/// that sends it needs some microseconds.
const A_MOMENT: Duration = Duration::from_millis(5);

/// Sends messages without ever waiting for the recorder.
///
/// The threads that serve the hardware must not stop because the recorder is
/// slow. The watch ends the process if [`Self::has_stopped`].
#[derive(Clone, Debug)]
pub struct Outbox {
    socket: Arc<UnixStream>,
    queue: Arc<Queue>,
    contact: Arc<Mutex<Contact>>,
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
    /// The last message was added.
    has_ended: bool,
}

#[derive(Debug)]
struct Item {
    added: Instant,
    content: Content,
}

#[derive(Debug)]
enum Content {
    Message { bytes: Vec<u8>, is_last: bool },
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
                Content::Message { bytes, .. } => batch.extend(bytes),
                Content::Flush(done) => return Some(done),
            }
        }
        None
    }
}

impl Outbox {
    pub fn start(socket: UnixStream, alarm: Arc<Alarm>) -> io::Result<Self> {
        let out = Self {
            socket: Arc::new(socket),
            queue: Arc::default(),
            contact: Arc::new(Mutex::new(Contact::new(Instant::now()))),
            alarm,
        };
        let sender = out.clone();
        spawn("send messages", move || {
            let mut batch = Vec::new();
            loop {
                let flushed = sender.queue.take(&mut batch);
                if send_all(&sender.socket, &batch).is_err() {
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

    pub fn contact(&self) -> MutexGuard<'_, Contact> {
        // Every change is complete before anything can panic.
        self.contact.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Nothing follows [`FromCameras::Closed`]. The threads that read requests and switch the
    /// acknowledgement do not know when that is sent, so they can still have an answer.
    pub fn send(&self, message: FromCameras) {
        self.contact().sending(&message, Instant::now());
        let is_last = matches!(message, FromCameras::Closed(_));
        match encode(message) {
            Ok(bytes) => self.put(Content::Message { bytes, is_last }),
            Err(error) => self.alarm.raise_with(ExitReason::Panicked, error),
        }
    }

    fn put(&self, content: Content) {
        let mut waiting = self.queue.lock();
        if let Content::Message { is_last, .. } = content {
            if waiting.has_ended {
                return;
            }
            waiting.has_ended = is_last;
        }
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
    /// this process ends. Returns whether that happened.
    ///
    /// Without a `limit` it waits until the alarm, which the watch raises if the
    /// recorder does not read.
    pub fn flush(&self, limit: Option<Duration>) -> bool {
        let (done, is_done) = sync_channel(1);
        self.put(Content::Flush(done));
        if let Some(limit) = limit {
            return is_done.recv_timeout(limit).is_ok();
        }
        loop {
            match is_done.recv_timeout(CHECK_INTERVAL) {
                Ok(()) => return true,
                Err(RecvTimeoutError::Timeout) if self.alarm.raised().is_none() => {}
                Err(_) => return false,
            }
        }
    }

    /// Whether the recorder is so far behind with reading that a message which can be
    /// missing should be left out.
    ///
    /// The socket keeps what the recorder has not read when this process ends, but only
    /// as much as fits. What the queue still has is lost then. So it would be too late to
    /// wait only until messages stay in the queue.
    pub fn is_crowded(&self) -> bool {
        // Without an answer nothing is known, and then nothing is left out.
        self.oldest() > A_MOMENT
            || unread(&self.socket).is_ok_and(|(unread, room)| unread > room / CROWDED_SHARE)
    }

    /// Whether the recorder does not live or does not read any more.
    pub fn has_stopped(&self) -> bool {
        self.contact().has_stopped(Instant::now()) || self.oldest() > READING_LIMIT
    }

    /// The age of the oldest message that the system has not taken yet.
    fn oldest(&self) -> Duration {
        let waiting = self.queue.lock();
        let first = waiting.items.front().map(|item| item.added);
        let oldest = waiting.sending_since.or(first);
        oldest.map_or(Duration::ZERO, |added| added.elapsed())
    }
}

/// The memory that the messages take which the other side has not read, and the most that
/// they can take.
fn unread(socket: &UnixStream) -> io::Result<(usize, usize)> {
    let mut unread: libc::c_int = 0;
    // SAFETY: The descriptor is open, and the request writes one number to this address.
    if unsafe { libc::ioctl(socket.as_raw_fd(), libc::TIOCOUTQ, &raw mut unread) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let room = sockopt::socket_send_buffer_size(socket)?;
    Ok((usize::try_from(unread).unwrap_or(0), room))
}

#[cfg(test)]
mod tests {
    use cam_recorder_camera_protocol::MessageReader;

    use super::*;

    /// Nobody sends here, as if the thread for it did not get its turn.
    #[test]
    fn messages_that_stay_in_the_process_leave_no_room() {
        let (socket, _theirs) = UnixStream::pair().unwrap();
        let out = Outbox {
            socket: Arc::new(socket),
            queue: Arc::default(),
            contact: Arc::new(Mutex::new(Contact::new(Instant::now()))),
            alarm: Arc::new(Alarm::new().unwrap()),
        };
        assert!(!out.is_crowded());
        out.send(FromCameras::PoolTaken { handover: 1 });
        std::thread::sleep(2 * A_MOMENT);
        assert!(out.is_crowded());
    }

    /// The recorder would take it for a broken rule, and then trust no report.
    #[test]
    fn nothing_follows_the_last_message() {
        let (socket, theirs) = UnixStream::pair().unwrap();
        let out = Outbox::start(socket, Arc::new(Alarm::new().unwrap())).unwrap();
        for message in [
            FromCameras::PoolTaken { handover: 1 },
            FromCameras::Closed(None),
            FromCameras::PoolTaken { handover: 1 },
        ] {
            out.send(message);
        }
        assert!(out.flush(None));
        out.socket.shutdown(std::net::Shutdown::Write).unwrap();
        let mut reader = MessageReader::new();
        let received = std::iter::from_fn(|| reader.read::<FromCameras>(&theirs).unwrap());
        let expected = [
            FromCameras::PoolTaken { handover: 1 },
            FromCameras::Closed(None),
        ];
        assert!(received.eq(expected));
    }
}
