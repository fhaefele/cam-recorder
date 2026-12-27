//! Stores finished Recording Segments as HDF5 files that nobody has to doubt.
//!
//! [`store`] takes a segment with its images, writes the recording under a
//! temporary name, compares the file with the images in memory, and only then
//! gives it its final name:
//!
//! ```text
//! take-000001.incomplete.h5   says "incomplete"
//!   write, close, verify
//! take-000001.incomplete.h5   says "complete"
//!   verify again, sync, link
//! take-000001.h5
//! ```
//!
//! So a file with a final name is always complete, whatever happens to the
//! process or the disk. A file with a temporary name is never a finished
//! recording, whatever it says.
//!
//! # Two ways
//!
//! The writer uses the HDF5 C library and compresses chunks itself. The verifier
//! reads with another library and knows on its own where everything belongs.
//! Both start from the segment and share only what has to be decided once: the
//! frame statistics and texts that had to be shortened.
//!
//! # Memory
//!
//! The length of a recording does not matter. Each of the 8 threads needs four
//! chunks while it compresses, and about two images and a chunk while it
//! verifies.

mod content;
mod hdf5;
mod input;
mod losses;
mod probe;
mod store;
mod text;
mod timing;
mod verify;
mod write;

pub use input::{CapturedImage, SessionRecord, UnstorableSession};
pub use store::{Publication, Published, Written, write_segment};

/// Why a segment could not be stored. It ends as a text in the session log.
pub(crate) type Failure = Box<dyn std::error::Error + Send + Sync>;

#[cfg(test)]
mod tests;
