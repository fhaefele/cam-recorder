use std::{
    io,
    os::unix::net::UnixStream,
    sync::{
        Arc,
        mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
    },
    time::Duration,
};

use cam_recorder_camera_protocol::{ExitReason, FromCameras, encode, send_all};

use crate::{alarm::Alarm, spawn};

/// Messages that may wait for the recorder. With one sample of the front input per
/// millisecond this is about four seconds.
const WAITING_MESSAGES: usize = 4096;
/// Messages that wait are sent together up to this size.
const BATCH_BYTES: usize = 64 * 1024;

/// Sends messages without ever waiting for the recorder.
///
/// The threads that serve the hardware must not stop because the recorder is
/// slow. If it does not read for seconds, the process ends.
#[derive(Clone, Debug)]
pub struct Outbox {
    queue: SyncSender<Item>,
    alarm: Arc<Alarm>,
}

#[derive(Debug)]
enum Item {
    Message(Vec<u8>),
    Flush(SyncSender<()>),
}

impl Outbox {
    pub fn start(socket: UnixStream, alarm: Arc<Alarm>) -> io::Result<Self> {
        let (queue, items) = sync_channel(WAITING_MESSAGES);
        let on_error = Arc::clone(&alarm);
        spawn("send messages", move || {
            if write(&socket, &items).is_err() {
                on_error.raise(ExitReason::RecorderGone);
            }
        })?;
        Ok(Self { queue, alarm })
    }

    pub fn send(&self, message: FromCameras) {
        match encode(message) {
            Ok(bytes) => self.put(Item::Message(bytes)),
            Err(error) => self.alarm.raise_with(ExitReason::Panicked, error),
        }
    }

    fn put(&self, item: Item) {
        match self.queue.try_send(item) {
            // Without the thread that writes, the alarm is already raised.
            Ok(()) | Err(TrySendError::Disconnected(_)) => {}
            Err(TrySendError::Full(_)) => self.alarm.raise(ExitReason::RecorderNotReading),
        }
    }

    /// Waits until everything was handed to the system, which delivers it even if
    /// this process ends.
    pub fn flush(&self, limit: Duration) {
        let (done, is_done) = sync_channel(1);
        self.put(Item::Flush(done));
        let _ = is_done.recv_timeout(limit);
    }
}

fn write(socket: &UnixStream, items: &Receiver<Item>) -> io::Result<()> {
    let mut batch = Vec::new();
    while let Ok(first) = items.recv() {
        batch.clear();
        let mut next = Some(first);
        while let Some(item) = next.take() {
            match item {
                Item::Message(bytes) => batch.extend(bytes),
                Item::Flush(done) => {
                    send_all(socket, &batch)?;
                    batch.clear();
                    let _ = done.send(());
                }
            }
            if batch.len() < BATCH_BYTES {
                next = items.try_recv().ok();
            }
        }
        send_all(socket, &batch)?;
    }
    Ok(())
}
