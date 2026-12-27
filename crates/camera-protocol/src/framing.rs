use std::{
    error::Error,
    fmt,
    io::{self, ErrorKind, Read},
    os::unix::net::UnixStream,
};

use rustix::{
    io::retry_on_intr,
    net::{SendFlags, send},
};

use crate::{Input, Malformed, Wire};

/// The largest message, which is one of about a thousand grants.
///
/// It bounds what a wrong length can cost, and it bounds how long one message
/// can hold up the next, which is some microseconds.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;

const LENGTH_BYTES: usize = size_of::<u32>();

/// The bytes of a message with their length in front.
pub fn encode(message: impl Wire) -> Result<Vec<u8>, MessageTooLong> {
    let mut bytes = vec![0; LENGTH_BYTES];
    message.put(&mut bytes);
    let length = bytes.len() - LENGTH_BYTES;
    match u32::try_from(length) {
        Ok(prefix) if length <= MAX_MESSAGE_BYTES => {
            bytes[..LENGTH_BYTES].copy_from_slice(&prefix.to_le_bytes());
            Ok(bytes)
        }
        _ => Err(MessageTooLong { bytes: length }),
    }
}

/// Sends all bytes, or fails after the write timeout of the socket.
///
/// After a failure the other side may have a part of them, so the connection is
/// of no use any more. There is no signal if the other side is gone.
pub fn send_all(socket: &UnixStream, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        let sent = retry_on_intr(|| send(socket, bytes, SendFlags::NOSIGNAL))?;
        bytes = &bytes[sent..];
    }
    Ok(())
}

/// Reads messages one by one.
///
/// It never reads more than the current message from the source, because an
/// image pool can follow, which has a reader of its own.
#[derive(Debug, Default)]
pub struct MessageReader {
    buffer: Vec<u8>,
}

impl MessageReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// The next message, or `None` if the source ended after the previous one.
    pub fn read<M: Wire>(&mut self, mut source: impl Read) -> Result<Option<M>, ReadError> {
        let mut length = [0; LENGTH_BYTES];
        let first = loop {
            match source.read(&mut length) {
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                result => break result?,
            }
        };
        if first == 0 {
            return Ok(None);
        }
        source.read_exact(&mut length[first..]).map_err(cut_off)?;
        let length = u32::from_le_bytes(length) as usize;
        if length > MAX_MESSAGE_BYTES {
            return Err(ReadError::TooLong(MessageTooLong { bytes: length }));
        }
        self.buffer.resize(length, 0);
        source.read_exact(&mut self.buffer).map_err(cut_off)?;
        Ok(Some(Input::new(&self.buffer).whole()?))
    }
}

fn cut_off(error: io::Error) -> ReadError {
    match error.kind() {
        // The second one if the other side had not read everything.
        ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset => ReadError::CutOff,
        _ => ReadError::Io(error),
    }
}

/// A message has more than [`MAX_MESSAGE_BYTES`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MessageTooLong {
    pub bytes: usize,
}

impl fmt::Display for MessageTooLong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "a message of {} B is longer than {MAX_MESSAGE_BYTES} B",
            self.bytes
        )
    }
}

impl Error for MessageTooLong {}

/// No further message can be read, because nobody knows where one would start.
#[derive(Debug)]
pub enum ReadError {
    Io(io::Error),
    /// The other side ended within a message.
    CutOff,
    TooLong(MessageTooLong),
    Malformed(Malformed),
}

impl From<io::Error> for ReadError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<Malformed> for ReadError {
    fn from(error: Malformed) -> Self {
        Self::Malformed(error)
    }
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(_) => f.write_str("cannot read a message"),
            Self::CutOff => f.write_str("the connection ended within a message"),
            Self::TooLong(error) => error.fmt(f),
            Self::Malformed(error) => error.fmt(f),
        }
    }
}

impl Error for ReadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::CutOff | Self::TooLong(_) | Self::Malformed(_) => None,
        }
    }
}
