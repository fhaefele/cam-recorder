//! Installing, updating and rolling back the programs of cam-recorder.
//!
//! [`Installation`] changes the programs of one user on Linux. On macOS and
//! Windows only the viewer exists, which is a single file that is replaced by
//! hand, so only [`manifest`] is available there.
//!
//! # Layout
//!
//! ```text
//! ~/.local/share/cam-recorder/
//!     versions/1.0.0-0123456789ab-ba9876543210/   programs and manifest.json
//!     generations/7/                              the active and the previous version
//!     current -> generations/7
//!     python/                                     replaced links of the Python recorder
//!     lock
//! ~/.local/bin/cam-recorder -> ~/.local/share/cam-recorder/current/programs/cam-recorder
//! ```
//!
//! # What is protected
//!
//! - A version is complete, checked and synced to disk before anything leads to
//!   it, and is never changed afterwards. Its name contains the checksum of its
//!   manifest, which contains those of all files.
//! - The active and the previous version change together when `current` is
//!   replaced in one step. Whatever ends the installer before that, also a power
//!   failure, leaves the version working that was active.
//! - Only one process changes an installation at a time. Others are refused.
//! - A running program keeps its version. Versions that are neither active nor
//!   previous are removed only when no program of this user runs them.
//! - A command that belongs to somebody else is never replaced. The only
//!   exception is the Python recorder that uv installed, if the operator asks for
//!   it. The environment of uv stays as it is, and one command gives the names
//!   back.
//! - Only files with names of a release are deleted, never a whole directory. A
//!   recording that somebody put into the installation stays there.
//!
//! # What is not protected
//!
//! The checksums find damage. They do not prove who made a release.
//! `uv tool uninstall` removes the commands of the Python recorder also while
//! they lead here. [`Installation::use_native`] creates them again.

pub mod manifest;

#[cfg(target_os = "linux")]
mod commands;
#[cfg(target_os = "linux")]
mod disk;
#[cfg(target_os = "linux")]
mod error;
#[cfg(target_os = "linux")]
mod installation;
#[cfg(target_os = "linux")]
mod probe;
#[cfg(target_os = "linux")]
mod release;
#[cfg(target_os = "linux")]
mod running;
#[cfg(target_os = "linux")]
mod versions;

#[cfg(all(test, target_os = "linux"))]
mod tests;

#[cfg(target_os = "linux")]
pub use {
    commands::Owner,
    error::Error,
    installation::{Change, Installation, Options, Status, Version},
    running::InstalledVersion,
    versions::Running,
};
