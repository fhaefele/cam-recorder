use std::io;

/// Where a failure or the end of the process is most interesting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// The file exists and is empty.
    Created,
    /// Everything but the images was given to the library.
    MetadataWritten,
    ChunkWritten,
    /// The library has closed the file.
    Written,
    /// The file was compared with the segment for the first time.
    Verified,
    MarkedComplete,
    /// The file was compared a second time and is about to be published.
    ReadyToPublish,
    /// The file has its last name.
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
pub(crate) trait Probe: Sync {
    fn reached(&self, _: Step) -> io::Result<()> {
        Ok(())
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
