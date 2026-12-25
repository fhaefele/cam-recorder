//! Recording concepts shared by the recorder and the viewer.
//!
//! This crate performs no I/O and knows nothing about cameras, files or
//! browsers.

mod pixel_format;

pub use pixel_format::{PixelFormat, UnknownPixelFormat};
