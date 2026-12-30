use std::io;

/// Where a failure or the end of the process is most interesting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd)]
pub(crate) enum Step {
    /// The file exists and is empty.
    Created,
    /// Everything but the images was given to the library.
    MetadataWritten,
    ChunkWritten,
    /// The helper is about to ask the kernel to write flushed pages.
    #[cfg(target_os = "linux")]
    Writeback,
    /// The library has closed the file.
    Written,
    /// The file was compared with the segment for the first time.
    Verified,
    /// A change of the file has its copy in memory, and the file is as before.
    Copied,
    /// What a change adds is behind the end of the file, and nothing else is
    /// different yet.
    RoomMade,
    /// A change is about to write a part of the file that is in use.
    Overwriting,
    MarkedComplete,
    /// The file was compared a second time.
    ReadyToSync,
    /// The file is safe on the disk and may be published. From here on only the
    /// end of the process is of interest, and errors have no effect.
    Cleared,
    /// The file has got its last name if it could.
    Named,
    /// The last name is safe on the disk.
    Stored,
}

/// The place of a chunk in the file. Everything is counted from 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Place {
    /// In the order of the segment.
    pub camera: usize,
    pub image: u64,
    /// The first row.
    pub row: usize,
}

/// Lets tests disturb a store at every step and make the mistakes that the
/// verifier has to find.
pub(crate) trait Probe: Send + Sync {
    fn reached(&self, _: Step) -> io::Result<()> {
        Ok(())
    }

    /// Changes which image of a camera is stored as its `image`-th one.
    fn source(&self, _camera: usize, image: u64) -> u64 {
        image
    }

    /// Changes the samples of a chunk before they are compressed.
    fn samples(&self, _: Place, _: &mut [u8]) {}

    /// Changes where a chunk is written. `None` leaves it out.
    fn place(&self, place: Place) -> Option<Place> {
        Some(place)
    }
}

/// Nothing is disturbed.
pub(crate) struct Production;

impl Probe for Production {}
