mod csi;
mod front_input;
mod keys;
mod time;

pub use front_input::{FrontInput, InputSample};
pub use time::MonotonicNanos;

/// Somebody asked for a recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordingRequest {
    pub source: RequestSource,
    /// When the request reached the computer: the first byte of the key, or the
    /// first sample with the active level.
    pub detected: MonotonicNanos,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestSource {
    Keyboard,
    FrontGpi0,
}
