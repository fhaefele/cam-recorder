use std::{
    io,
    os::unix::net::UnixStream,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU64, Ordering::Relaxed},
        mpsc::{Receiver, RecvTimeoutError},
    },
    time::Duration,
};

use cam_recorder_camera_protocol::{ToCameras, encode};
use rustix::{
    io::Errno,
    net::{SendFlags, send},
};

/// Twice as often as the camera process expects it.
const ALIVE_INTERVAL: Duration = Duration::from_millis(500);

/// The recorder's end of the socket, for the threads that write to it.
#[derive(Debug)]
pub struct Connection {
    socket: UnixStream,
    writing: Mutex<Writing>,
    /// How many messages were read.
    read: AtomicU64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Writing {
    BetweenMessages,
    /// A message may have ended in the middle, so nothing can follow.
    Broken,
}

impl Connection {
    pub fn new(socket: UnixStream) -> Self {
        Self {
            socket,
            writing: Mutex::new(Writing::BetweenMessages),
            read: AtomicU64::new(0),
        }
    }

    pub fn socket(&self) -> &UnixStream {
        &self.socket
    }

    /// Lets `message` write something whole, with nothing of other threads in it.
    pub fn write<E: From<io::Error>>(
        &self,
        message: impl FnOnce(&UnixStream) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        if *writing == Writing::Broken {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe).into());
        }
        *writing = Writing::Broken;
        message(&self.socket)?;
        *writing = Writing::BetweenMessages;
        Ok(())
    }

    pub fn count_message(&self) {
        self.read.fetch_add(1, Relaxed);
    }

    /// Shows the camera process that the recorder lives and what it has read, until
    /// `ended` is closed or nobody can hear it.
    pub fn show_life(&self, ended: &Receiver<()>) {
        while ended.recv_timeout(ALIVE_INTERVAL) == Err(RecvTimeoutError::Timeout) {
            let read = self.read.load(Relaxed);
            let Ok(alive) = encode(ToCameras::Alive { read }) else {
                unreachable!("a number fits into a message");
            };
            if self.write(|socket| send_at_once(socket, &alive)).is_err() {
                return;
            }
        }
    }
}

/// Leaves the message out if the process does not read. Waiting would hold up the
/// recorder, and the limits of the requests notice such a process.
fn send_at_once(socket: &UnixStream, message: &[u8]) -> io::Result<()> {
    match send(socket, message, SendFlags::NOSIGNAL | SendFlags::DONTWAIT) {
        Ok(sent) if sent == message.len() => Ok(()),
        Ok(_) => Err(io::ErrorKind::WriteZero.into()),
        Err(Errno::AGAIN | Errno::INTR) => Ok(()),
        Err(error) => Err(error.into()),
    }
}
