//! Stores finished Recording Segments as HDF5 files that nobody has to doubt.
//!
//! A segment goes through three steps, which can run on different threads:
//!
//! 1. [`write_segment`] writes the recording under a temporary name and compares
//!    the file with the images in memory. This takes seconds.
//! 2. [`Written::publish`] gives the file its final name and releases the images.
//!    It needs the clearance of the [`Selector`], because a segment can turn out
//!    to be invalid until then. This only links the file and does not wait for
//!    its data.
//! 3. [`Published::finish`] waits until the name is safe on the disk and tells
//!    what to report.
//!
//! ```text
//! take-000001.incomplete.h5   says "incomplete"
//!   write, close, verify
//! take-000001.incomplete.h5   says "complete"
//!   verify again, sync
//!                             the selector clears it
//! take-000001.h5
//! ```
//!
//! So a file with a final name is always complete, whatever happens to the
//! process or the disk. A file with a temporary name is never a finished
//! recording, whatever it says.
//!
//! The second step belongs into the same turn of the loop that feeds the
//! selector:
//!
//! ```
//! use cam_recorder_segments::{NotCleared, Selector, Slot};
//! use cam_recorder_writer::{CapturedImage, Published, Written};
//!
//! enum Next {
//!     Finish(Published),
//!     /// The outcome has changed, so call [`Written::rewrite`] and ask again.
//!     Rewrite(Slot, Written, cam_recorder_segments::SegmentOutcome),
//! }
//!
//! fn publish(selector: &mut Selector<CapturedImage>, slot: Slot, written: Written) -> Next {
//!     match selector.clear_for_publication(slot, written.outcome()) {
//!         Ok(clearance) => {
//!             let published = written.publish(&clearance);
//!             // The images are released, so nothing holds the slot any more.
//!             selector.release(clearance).expect("the segment is dropped");
//!             Next::Finish(published)
//!         }
//!         Err(NotCleared::Changed { slot, outcome }) => Next::Rewrite(slot, written, outcome),
//!         Err(NotCleared::Unknown(slot)) => panic!("{slot:?} is not of this selector"),
//!     }
//! }
//! ```
//!
//! # Two ways
//!
//! The writer uses the HDF5 C library and compresses chunks itself. The verifier
//! reads with another library and knows on its own where everything belongs.
//! Both start from the segment and find the image of each row on their own. They
//! share only what has to be decided once: the frame statistics, texts that had
//! to be shortened, and what is known about a frame without an image.
//!
//! # Changes
//!
//! A file that was compared once is changed only to say `complete`, another
//! outcome or that something failed. What a change adds is safe on the disk
//! before anything else in the file is different, and without room for it the
//! file stays as it is. Then only a few bytes are replaced and synced at once.
//!
//! # Memory
//!
//! The length of a recording does not matter. Each of the 8 threads needs four
//! chunks while it compresses, and about two images and a chunk while it
//! verifies.
//!
//! [`Selector`]: cam_recorder_segments::Selector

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
