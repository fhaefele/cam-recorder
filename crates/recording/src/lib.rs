//! Reads recordings of `cam-recorder`, whoever wrote or damaged them.
//!
//! [`Recording::open`] reads everything but the images and checks it. The result
//! keeps three statements apart: the recorder *published* the file after it had
//! verified it ([`CompletionState`]), the capture is *complete*, and the
//! recording is *valid*, which means that nothing was lost. Contradictions are
//! [`Findings`], and [`Playback`] says whether the images can be shown.
//!
//! [`Recording::read_image`] reads single images. [`report`] describes a file
//! for `inspect`.
//!
//! # Files from somewhere else
//!
//! A file can be damaged by accident or on purpose. Sizes, types and storage are
//! checked before a value is read, all metadata together is limited to 64 MiB,
//! and an image to 32 MiB. Text of variable length and data in other files are
//! refused. Only regular files are opened.

mod consistency;
mod container;
mod contents;
mod evidence;
mod file;
mod findings;
mod images;
mod json;
mod load;
mod loader;
mod observed;
mod recording;
pub mod report;
mod timeline;
mod value;

pub use contents::{
    Camera, CompletionState, Compression, Configuration, Contents, Counts, Observations, Omitted,
    Rejections, StoredImages, StoredJson, Trigger, Window,
};
pub use findings::{Finding, Findings, Impact};
pub use images::{FrameError, Samples};
pub use json::Object;
pub use loader::{MetadataUse, RefusedValue};
pub use observed::ObservedFrame;
pub use recording::{FoundLayout, OpenError, OpenProblem, Playback, Recording, SCHEMA_VERSION};
pub use timeline::Timeline;
pub use value::{Attributes, Value};
