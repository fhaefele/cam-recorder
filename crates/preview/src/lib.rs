//! Shows live images of the cameras in a browser while recording.
//!
//! The recording always comes first. [`Preview::start`] returns three things:
//! the [`Feed`] for the thread that receives the images, the [`Reporter`] for
//! the thread that knows the state of the session, and the [`Preview`] itself.
//! No call of the first two waits, whatever the preview and its browsers do.
//!
//! **Images are borrowed, not copied.** To copy a group on the receiving thread
//! takes milliseconds of the five that it has at 200 Hz. To lend one takes
//! microseconds, and one group at most is lent. The preview copies the pixels
//! that it shows and gives the group back. Images that come meanwhile are
//! dropped for the preview and counted.
//!
//! **The preview runs on threads of the recorder with a low priority**, not in a
//! process of its own. A panic ends the preview with a warning, its share of the
//! processor is limited, and its files count against a limit of memory. A
//! process would also contain an abort, a stack overflow and errors in unsafe
//! code, but it would need a protocol and somebody to take back the images that
//! it held when it ended.
//!
//! **A page asks for each group of images.** It asks again when it has received
//! the last answer, so a slow page gets fewer images and never older ones, and
//! there is no queue. A page that stops reading holds one answer until its
//! connection is cut.

mod board;
mod configuration;
pub mod focus;
mod handover;
mod image_thread;
mod limits;
mod page;
mod picture;
mod presentation;
mod preview;
mod routes;
mod services;
mod status;

#[cfg(test)]
#[path = "../examples/simulation/mod.rs"]
mod simulation;

pub use configuration::Generation;
pub use handover::Feed;
pub use limits::memory_headroom;
pub use preview::{PreparedChange, Preview, Started};
pub use services::Services;
pub use status::{Ending, Outcome, Reporter, Status, Warning};
