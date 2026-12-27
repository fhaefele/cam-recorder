//! Installing and updating the programs of cam-recorder.
//!
//! [`Installation`] changes the programs of one user on Linux. On macOS and
//! Windows only the viewer exists, which is a single file that is replaced by
//! hand, so there is no installation there.
//!
//! # Layout
//!
//! ```text
//! ~/.local/share/cam-recorder-install/
//!     versions/1.0.0-0123456789ab-ba9876543210/   programs and manifest.json
//!     current -> versions/1.0.0-0123456789ab-ba9876543210
//!     settings.json                               where the commands are
//!     lock
//! ~/.local/bin/cam-recorder -> ~/.local/share/cam-recorder-install/current/cam-recorder
//! ```
//!
//! # What is protected
//!
//! - A version is complete, checked and synced to disk before anything leads to
//!   it, and is never changed afterwards. Its name contains the checksum of its
//!   manifest, which contains those of all files.
//! - An update replaces `current` in one step. Whatever ends the installer before
//!   that, also a power failure, leaves the version working that was active. That
//!   one is deleted only after the new link is synced to disk.
//! - Only one process changes an installation at a time. Others are refused.
//! - A version stays while Linux shows a process that runs a program of it, or
//!   while a program holds it with [`keep_version_in_use`].
//! - A command that belongs to somebody else is never replaced. The installer
//!   names the owner and changes nothing.
//! - Only files that a manifest of the installation names are deleted, never a
//!   whole directory. Whatever else somebody put there stays.
//!
//! # What is not protected
//!
//! - Linux hides what a program with special rights runs. Only the installer calls
//!   [`keep_version_in_use`] so far, so an update can delete the version of another
//!   program that runs with such rights.
//! - The checksums find damage. They do not prove who made a release.
//! - In the moment in which an update deletes the old version, a program that is
//!   just being started through the old link may not be found.
#![deny(clippy::print_stdout, clippy::print_stderr)]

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
mod settings;
#[cfg(target_os = "linux")]
mod versions;

#[cfg(all(test, target_os = "linux"))]
mod tests;

#[cfg(target_os = "linux")]
pub use {
    commands::Owner,
    error::Error,
    installation::{Change, Installation, Options, OtherVersion, Status, Version},
    running::{InstalledVersion, keep_version_in_use},
    versions::Running,
};

/// Does nothing on this system, where no installer deletes a running program.
#[cfg(not(target_os = "linux"))]
pub fn keep_version_in_use() {}
