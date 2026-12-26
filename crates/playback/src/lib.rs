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
//! keeps its file open, so it goes on after the file was deleted or another one
//! took its name. After a file was replaced, the new one has a new ID. Images of
//! a file that was written to after it was opened are refused.

pub mod alignment;
mod clip;
mod collection;
mod file_state;
mod labels;
mod listing;
mod page;
mod player;
mod render;
mod session_log;
mod transfer_times;

pub use clip::{Clip, ClipCamera, Order, Positions};
pub use collection::{Collection, EntryState, Listed, Overview, RecordingId, Sources};
pub use listing::Directory;
pub use page::page;
pub use player::Player;
