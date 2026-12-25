//! Recording concepts shared by the recorder and the viewer.
//!
//! This crate performs no I/O and knows nothing about cameras, files or
//! browsers.

mod camera_name;
mod orientation;
mod pixel_format;
mod readout_region;
mod run_id;
mod segment_window;
mod utc_time;

pub use camera_name::{CameraName, UnknownCameraName};
pub use orientation::{Orientation, UnsupportedOrientation};
pub use pixel_format::{PixelFormat, UnknownPixelFormat};
pub use readout_region::{InvalidReadoutRegion, ReadoutRegion};
pub use run_id::RunId;
pub use segment_window::{InvalidSegmentWindow, SegmentWindow};
pub use utc_time::UtcTime;
