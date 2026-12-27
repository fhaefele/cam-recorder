use std::{array, error::Error, fmt, process};

/// The version of all messages. It changes with every change of their bytes or
/// meaning. Recorder and camera program are installed together, so only equal
/// versions work with each other.
pub const VERSION: u32 = 10;

const MARKER: [u8; 8] = *b"CRCAMERA";

/// The first bytes in each direction.
///
/// Both sides send theirs without waiting for the other. This layout must never
/// change, so that programs of different versions can still name the difference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hello {
    pub version: u32,
    pub process_id: u32,
}

impl Hello {
    pub const BYTES: usize = MARKER.len() + 4 + 4;

    pub fn of_this_process() -> Self {
        Self {
            version: VERSION,
            process_id: process::id(),
        }
    }

    pub fn into_bytes(self) -> [u8; Self::BYTES] {
        let mut bytes = [0; Self::BYTES];
        bytes[..8].copy_from_slice(&MARKER);
        bytes[8..12].copy_from_slice(&self.version.to_le_bytes());
        bytes[12..].copy_from_slice(&self.process_id.to_le_bytes());
        bytes
    }

    /// Accepts only this version.
    pub fn from_bytes(bytes: &[u8; Self::BYTES]) -> Result<Self, WrongHello> {
        if !bytes.starts_with(&MARKER) {
            return Err(WrongHello::NotThisProtocol);
        }
        let number = |start| u32::from_le_bytes(array::from_fn(|at| bytes[start + at]));
        let hello = Self {
            version: number(8),
            process_id: number(12),
        };
        if hello.version == VERSION {
            Ok(hello)
        } else {
            Err(WrongHello::OtherVersion(hello.version))
        }
    }
}

/// The other program cannot be used with this one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WrongHello {
    NotThisProtocol,
    OtherVersion(u32),
}

impl fmt::Display for WrongHello {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotThisProtocol => {
                f.write_str("the other program does not speak the camera protocol")
            }
            Self::OtherVersion(version) => write!(
                f,
                "the other program speaks version {version} of the camera protocol instead of \
                 {VERSION}, install recorder and camera program from the same release"
            ),
        }
    }
}

impl Error for WrongHello {}
