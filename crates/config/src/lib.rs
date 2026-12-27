//! Session files of the camera recorder.
//!
//! A session passes through three types, so that a program cannot mix up what
//! was written, what was asked for and what the cameras confirmed:
//!
//! 1. [`DeclaredSession`] comes from [`DeclaredSession::parse`], which looks at
//!    nothing but the given bytes.
//! 2. [`RequestedSession`] also knows its absolute recording directory. [`load`]
//!    produces it from a file.
//! 3. [`AppliedSession`] holds what the cameras report after they were set up.
//!
//! [`load`] only exists on Unix, where the recorder runs.
//!
//! [`TunedValues`] are the settings that can change during a session, and
//! [`Session::with_tuned_values`] checks them like a session file.
//!
//! The last two share the canonical JSON, its SHA-256, the effective TOML and
//! the names of recordings through [`Session`].

mod error;
mod filename;
mod float_text;
mod json;
#[cfg(unix)]
mod load;
mod number;
mod parse;
mod quantity;
mod render;
mod session;
mod settings;
mod table;
mod tuned;

pub use error::{Bounds, ConfigError, Diagnostic};
pub use filename::FilenameTemplate;
#[cfg(unix)]
pub use load::{LoadError, LoadProblem, LoadedSession, load};
pub use number::Actual;
pub use render::Tables;
pub use session::{
    AppliedSession, CameraReadback, DeclaredSession, Readback, ReadbackError, RequestedSession,
    Session,
};
pub use settings::{
    Camera, CameraSettings, GpioEdge, Hardware, KeyboardBinding, Preview, Recording, Settings,
    TimingLimit,
};
pub use tuned::{TunedCamera, TunedValues};

/// The most bytes a session file, its canonical JSON or its effective TOML may
/// have, comments included.
pub const MAX_DOCUMENT_BYTES: usize = 4 * 1024 * 1024;
