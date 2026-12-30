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
//! file stays as it is. Then the file gets its new end, and after that a single
//! page is written that leads to the new parts. So if the process is killed at
//! any time, all images can be read, and the file says either what it said
//! before or what it should say now. A change that would need two pages is
//! refused.
//!
//! So that this does not happen, the attribute `failure_cause` has at most 500
//! bytes of the reason why a capture ended early. The loss "capture incomplete:
//! …" in the file has up to 4000 bytes with these words, but it is left out if
//! the list of losses is full. [`Publication::Incomplete`] has up to 64,000
//! bytes for the session log.
//!
//! # Threads and memory
//!
//! Each of the `threads` of a segment needs four chunks while it compresses, and
//! about two images and a chunk while it verifies. The length of a recording
//! matters only for its images, which the segment holds until it is published,
//! and for some numbers per frame. On Linux one additional thread per large
//! segment can ask the kernel to start writing dirty pages while compression
//! continues. The writer joins it before closing the datasets. It holds no
//! images and does not replace the final sync.
//!
//! Two segments that are written at once need all of that twice, and their
//! threads compete with those that receive images. So divide the threads among
//! the writers, for example 8 for one or 4 for each of two. The HDF5 library works
//! for one of them at a time, so a disk that hangs stops both.
//!
//! # Ending a session
//!
//! [`write_segment`] and [`Written::rewrite`] cannot be cancelled. After the end
//! of the acquisition the selector knows every outcome, so wait for the writes in
//! progress and let each go through the steps above. [`Published::finish`] belongs
//! to that: until it returns, a power failure can take the final name away. If
//! the process ends earlier, a file without a final name stays under its temporary
//! one, and nothing else is lost.
//!
//! [`Selector`]: cam_recorder_segments::Selector

mod content;
mod hdf5;
mod input;
mod losses;
mod probe;
mod store;
mod timing;
mod verify;
mod write;

pub use input::{CapturedImage, SessionRecord, UnstorableSession};
pub use store::{Publication, Published, PublishedFile, Written, write_segment};

/// Why a segment could not be stored. It ends as a text in the session log.
pub(crate) type Failure = Box<dyn std::error::Error + Send + Sync>;

#[cfg(test)]
mod tests;
