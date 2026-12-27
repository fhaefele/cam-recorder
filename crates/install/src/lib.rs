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
//! # What the installer knows about an installation
//!
//! Nothing else is remembered, and none of this follows from the rest. A change that
//! is refused, or fails before its version is active, leaves complete versions,
//! commands and settings as they were. It can remove what an interrupted
//! installation left, and leave an empty directory. If it fails later, the message
//! says which part was done.
//!
//! | Fact | Where it is | If it is missing | If it is wrong |
//! |---|---|---|---|
//! | Which files a version has | its `manifest.json`, whose checksum is in the name of the directory | The files are nobody's. An update works, says that it could not compare the versions, and names the directory, which stays. | The same. |
//! | Which version is active | `current` | The commands do nothing. The next installation makes its version active. Until then all complete versions stay, and the new one must have what they have. | A link or file of somebody else: every change is refused. A version that is gone: an update works and says that it could not compare. The same release gets another directory, so that the link does not lead to it before it is checked. |
//! | Where the commands are | `settings.json`. A first installation that failed keeps it as long as a command is left. | Every change is refused until an installation names the directory. | Unreadable: the same, after moving it away. A directory that is gone, or whose commands cannot be examined: an update is refused until another one is named, but the usual one is created again if it is gone. A directory without commands of this installation: installing and uninstalling name it. |
//! | Which commands there are | the links in that directory, by name and absolute target | The next installation creates them. Uninstalling says that there were none. | A name that belongs to somebody else: a change that needs it is refused, others leave it alone. |
//! | What an interrupted installation left | names with `.new`, and permissions that nobody else gives a file | An unfinished file whose permissions were changed is one of somebody else. It stays and is named. | The same. |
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
//!   while a program holds its directory with [`keep_version_in_use`].
//! - The installer only removes or replaces what it recognises as its own right
//!   before that: a link by its name and where it leads, a file by its name and
//!   content. A version is always a directory itself. Everything else stays and is
//!   named, also a command that belongs to somebody else.
//! - Something of somebody else in a place that a change needs stops the change
//!   before it begins.
//! - A release is read completely and compared with its manifest before anything
//!   is changed.
//!
//! # What is not protected
//!
//! - Linux hides what a program with special rights runs. Only the installer calls
//!   [`keep_version_in_use`] so far, so an update can delete the version of another
//!   program that runs with such rights.
//! - A program that Linux hides waits for the lock of its version while an installer
//!   looks at that. If the installer then deletes the version before the program has
//!   the lock, the program loses its files.
//! - On a network file system, the lock of a version only works within one computer.
//!   An update can delete a version that a program on another computer uses.
//! - A program that somebody else puts in the place of a file between the last look
//!   at it and the change right after that is not noticed.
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
mod ownership;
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
