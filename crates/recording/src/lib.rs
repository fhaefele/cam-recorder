//! Reads recordings of `cam-recorder`, whoever wrote or damaged them.
//!
//! [`Recording::open`] reads everything but the images and checks it. The result
//! keeps three statements apart: the recorder *published* the file after it had
//! verified it ([`Recording::is_published`]), the capture is *complete*, and the
//! recording is *valid*, which means that nothing was lost. Contradictions are
//! [`Findings`], and [`Playback`] says whether the images can be shown.
//!
//! [`Recording::read_image`] reads single images. [`report`] describes a file
//! for `inspect`.
//!
//! # Files from somewhere else
//!
//! A file can be damaged by accident or on purpose. Every read is checked before
//! memory for it is allocated: everything that describes the images is limited
//! to 64 MiB together, the list of their chunks to another 64 MiB, and an image
//! to 32 MiB. Text of variable length is refused. Only regular files are
//! opened, and never another one that a file refers to.
//!
//! [`Recording::open`] finds every chunk of every image, so an image that was
//! never written or that the file has twice shows there. Checksums and samples
//! are only checked when an image is read.

mod budget;
mod consistency;
mod container;
mod contents;
mod evidence;
mod file;
mod findings;
mod images;
mod json;
pub mod layout;
mod load;
mod loader;
mod recording;
pub mod report;
mod session_file;
mod timeline;
mod value;

pub use budget::{MetadataUse, RefusedValue};
pub use contents::{
    Camera, CompletionState, Compression, Configuration, Contents, Counts, Observations, Omitted,
    Rejections, StoredImages, StoredJson, Trigger, Window,
};
pub use file::{open_regular, open_regular_no_link};
pub use findings::{Finding, Findings, Impact};
pub use images::{FrameError, Samples};
pub use json::Object;
pub use recording::{FoundLayout, OpenError, OpenProblem, Playback, Recording, SCHEMA_VERSION};
pub use timeline::Timeline;
pub use value::{Attributes, Value};
