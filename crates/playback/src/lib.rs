//! Shows recordings in a browser.
//!
//! A [`Collection`] knows the recordings and opens them, [`Clip`] says which
//! images belong together, and [`Player`] answers the requests of the [`page`].
//!
//! # Which images are shown together
//!
//! The images of several cameras are put side by side by the pulse that caused
//! them, see [`alignment`]. If that cannot be proven, the reason is shown and no
//! image. The recorded order is available on request only, and says so.
//!
//! # Files that change
//!
//! An ID of a recording stands for one content of one file. An open recording
//! keeps its file open, so it goes on after the file was renamed or deleted, or
//! another one took its name. The system reports a new name like a change of the
//! content, so what the recording says about itself is compared then. After a file
//! was replaced or written to, the new content has a new ID, and the old one shows
//! nothing of it.

pub mod alignment;
mod clip;
mod collection;
mod identity;
mod labels;
mod listing;
mod page;
mod player;
mod publications;
mod render;
mod session_log;
mod transfer_times;

pub use clip::{Clip, ClipCamera, Order, Positions};
pub use collection::{Collection, EntryState, Listed, Overview, RecordingId, Sources};
pub use listing::Directory;
pub use page::page;
pub use player::Player;
pub use publications::Publications;
