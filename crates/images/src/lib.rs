//! Image slots in shared memory, filled by the camera process and kept by the
//! recorder.
//!
//! One slot holds the images of one group, with a place of its own size for
//! each camera. A pool has a fixed number of slots and one layout. A changed
//! layout needs a new pool, and images of the old one stay readable until their
//! last lease ends.
//!
//! # Who may write a slot
//!
//! | State | Next step | Writer |
//! | --- | --- | --- |
//! | free | [`ImagePool::grant`] | nobody |
//! | granted | [`CameraPool::begin`], [`SlotWriter::finish`], [`ImagePool::accept`] | the camera process |
//! | retained | drop of the last [`ImageLease`] or [`CameraImage`] | nobody |
//!
//! The recorder never writes. No call waits for a slot: [`ImagePool::grant`]
//! returns `None` and [`CameraPool::begin`] returns [`BeginError::NoGrantedSlot`].
//!
//! # What holds whatever the other process does
//!
//! - Each grant is accepted once and only for the slot, pool and cameras it was
//!   issued for. Everything else is an [`InvalidMessage`] and changes nothing.
//! - Within a program, a [`Grant`] comes only from the pool and a [`FilledSlot`]
//!   only from a writer that has ended.
//! - A message about any other pool is refused, also after a restart of the
//!   recorder.
//! - A retained slot is not granted again before its last lease ends.
//! - A camera process accepts only grants issued for its own handover of the
//!   pool, and each of them once. A handover that is not the latest is refused.
//! - A pool with granted slots cannot be handed over, so no slot is lost between
//!   two processes.
//! - Neither process can resize the memory, and the recorder owns it. If the
//!   camera process ends, all images stay readable.
//! - Shared memory is accessed only as atomic words and copied from there. A
//!   forbidden write of the other process can change samples, but it cannot
//!   cause undefined behaviour in this one.
//!
//! # What rests on the channel
//!
//! [`Grant::from_bytes`] and [`FilledSlot::from_bytes`] must get exactly the
//! bytes that the other process sent. What else the channel has to provide is
//! described at [`FilledSlot`].
//!
//! # What rests on the camera process
//!
//! It has to stop writing a slot when it returns it, because the system offers
//! no way to withdraw write access from another process. This crate makes it
//! hold there: a slot is writable for the camera process only from
//! [`CameraPool::begin`] to [`SlotWriter::finish`]. A stray write of the camera
//! SDK to any other slot ends that process. If the system
//! refuses to make a slot read-only again, or to take the memory back when the
//! [`CameraPool`] is dropped, the process ends at once with
//! [`WRITABLE_MEMORY_EXIT_CODE`]. A program that maps the memory without this
//! crate, or an SDK error that hits the slot being filled, can still store wrong
//! samples without notice.
//!
//! The recorder maps all slots read-only, so its own errors cannot change
//! images either.
//!
//! # Rejected designs
//!
//! Plain slices into the shared memory would save a copy, but safe code could
//! then observe a write of the other process, which is undefined behaviour.
//! One shared memory object per slot, sealed against writing once it is full,
//! would withdraw write access, but such a seal is final and every group would
//! need new pages during the capture. Slot states in the shared memory would
//! save messages, but the camera process could then change who owns a slot.
//! Lock-free slot states would avoid a mutex that is held for a few
//! instructions, at the price of an ordering argument of our own.

mod camera_side;
mod grant;
mod handover;
mod layout;
mod ledger;
mod mapping;
#[doc(hidden)]
pub mod phases;
mod pool;
mod pool_id;
mod samples;
#[cfg(all(test, not(miri)))]
mod test_support;

pub use camera_side::{BeginError, CameraPool, ImageWriter, SlotWriter, WrongImageSize};
pub use grant::{FilledSlot, Grant, GrantId, InvalidMessage, NotThisMessage};
pub use handover::{ReceiveError, SendError};
pub use layout::{ImageShape, SlotLayout, TooLarge};
pub use ledger::Usage;
pub use mapping::WRITABLE_MEMORY_EXIT_CODE;
pub use pool::{
    AllocateError, CameraImage, FreeError, Image, ImageLease, ImagePool, LeaseIdentity,
    PageResidence,
};
pub use pool_id::PoolId;
