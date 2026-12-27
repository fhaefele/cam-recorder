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
//!     settings.json                               commands, channel, cameras, shells
//!     loaded, built                               only while something is loaded or built
//!     lock
//! ~/.local/bin/cam-recorder -> ~/.local/share/cam-recorder-install/current/cam-recorder
//! ```
//!
//! # What the installer knows about an installation
//!
//! Nothing else is remembered. A change that is refused, or fails before its version
//! is active, leaves complete versions, commands and settings as they were. It can
//! remove what an interrupted installation left, and leave an empty directory. If it
//! fails later, the message says which part was done.
//!
//! | Fact | Where it is | If it is missing | If it is wrong |
//! |---|---|---|---|
//! | Which files a version has | its `manifest.json`, whose checksum is in the name of the directory | The files are nobody's. An update works, says that it could not compare the versions, and names the directory, which stays. | The same. |
//! | Which version is active | `current` | The commands do nothing. The next installation makes its version active, and a repair the installed one if there is only one. Until then all complete versions stay, and the new one must have what they have. | A link or file of somebody else: every change is refused. A version that is gone: an update works and says that it could not compare. The same release gets another directory, so that the link does not lead to it before it is checked. |
//! | Where the commands are | `settings.json`. A first installation that failed keeps it as long as a command is left. | Every change is refused until an installation names the directory. | Unreadable: the same, after moving it away. A directory that is gone, or whose commands cannot be examined: an update is refused until another one is named, but the usual one is created again if it is gone. A directory without commands of this installation: installing and uninstalling name it. |
//! | Which channel updates come from | `settings.json` | An update asks for it. | Another one is chosen with `--channel`. The installed version can be from the other channel, because a newer one stays. |
//! | Whether the computer has cameras | `settings.json` | The camera program of the installed version shows it. | It is chosen again with `--cameras` or `--no-cameras`. |
//! | Which lines a startup file got | `settings.json` | They stay and are named. | Lines that a person changed stay and are named. |
//! | Which commands there are | the links in that directory, by name and absolute target | A repair or the next installation creates them. Uninstalling says that there were none. | A name that belongs to somebody else: a change that needs it is refused, others leave it alone. |
//! | What an interrupted installation left | names with `.new`, and permissions that nobody else gives a file | An unfinished file whose permissions were changed is one of somebody else. It stays and is named. | The same. |
//! | What was being loaded or built | the private directories `loaded` and `built` with the mark of the installer. Keep no other files there. The next change removes them. | Without the mark they are somebody else's: every change is refused. | The same. |
//!
//! # What is protected
//!
//! - A version is complete, checked and synced to disk before anything leads to
//!   it, and is never changed afterwards. Its name contains the checksum of its
//!   manifest, which contains those of all files.
//! - If there is nothing newer, the installed version is installed again if it is
//!   damaged or does not have the camera program that is wanted. Everything else that a
//!   call asks for is done as well. A preview uses the same decision.
//! - A newer version is replaced by an older one only if somebody names the version or
//!   the file. Then the installer says so.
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
//! - All programs of a version print the commit that they were built from. A version
//!   becomes active only if that is the same for all, also for the camera program.
//! - The camera program is built before anything changes, from the source of the
//!   commit that the new version comes from. Without it, the installed version
//!   stays on a computer with cameras.
//! - Only the source of the commit and the settings of this user and of the
//!   administrator decide what is built. Cargo runs in `/`, because it also reads
//!   settings from all directories above the one it runs in.
//! - Cargo ends with the installer. A compiler that it has started finishes its
//!   package first.
//! - In the startup files of the shells, only the exact text that the installer
//!   wrote is changed or removed, and only if nobody else changes the file at the
//!   same moment.
//!
//! # Where versions come from
//!
//! The channel `stable` has the releases on GitHub. `main` has the newest commit of
//! the main branch that passed all checks, and only leads forwards. Both are loaded
//! with their checksum. No network is needed for anything else.
//!
//! # What is not protected
//!
//! - Linux hides what a program with special rights runs. The camera program does not
//!   hold its version itself. The recorder that starts it does, so only a camera
//!   program with such rights that outlives its recorder can lose its version.
//! - A program that Linux hides waits for the lock of its version while an installer
//!   looks at that. If the installer then deletes the version before the program has
//!   the lock, the program loses its files.
//! - On a network file system, the lock of a version only works within one computer.
//!   An update can delete a version that a program on another computer uses.
//! - A program that somebody else puts in the place of a file between the last look
//!   at it and the change right after that is not noticed.
//! - The checksums find damage. They do not prove who made a release. Whoever can
//!   publish releases of the repository or change its main branch decides what is
//!   installed.
//! - In the moment in which an update deletes the old version, a program that is
//!   just being started through the old link may not be found.
#![deny(clippy::print_stdout, clippy::print_stderr)]

mod choices;
mod maintenance;
pub mod manifest;
pub mod version;

pub use {
    choices::{Channel, Shell},
    maintenance::{CameraArguments, ChangeArguments, Maintenance, UpdateArguments},
};

#[cfg(target_os = "linux")]
mod camera;
#[cfg(target_os = "linux")]
mod commands;
#[cfg(target_os = "linux")]
mod computer;
#[cfg(target_os = "linux")]
mod disk;
#[cfg(target_os = "linux")]
mod error;
#[cfg(target_os = "linux")]
mod github;
#[cfg(target_os = "linux")]
mod installation;
#[cfg(target_os = "linux")]
mod ownership;
#[cfg(target_os = "linux")]
mod probe;
#[cfg(target_os = "linux")]
mod process;
#[cfg(target_os = "linux")]
mod release;
#[cfg(target_os = "linux")]
mod running;
#[cfg(target_os = "linux")]
mod settings;
#[cfg(target_os = "linux")]
mod shell;
#[cfg(target_os = "linux")]
mod versions;
#[cfg(target_os = "linux")]
mod work;

#[cfg(all(test, target_os = "linux"))]
mod tests;

#[cfg(target_os = "linux")]
pub use {
    camera::Sdk,
    commands::Owner,
    error::Error,
    installation::{
        Cameras, Change, Installation, Options, OtherVersion, Source, Status, Update, Version,
    },
    maintenance::{Report, ask, finish, plan},
    running::{InstalledVersion, keep_version_in_use},
    shell::{BlockState, ShellSetup},
    versions::Running,
};

/// Does nothing on this system, where no installer deletes a running program.
#[cfg(not(target_os = "linux"))]
pub fn keep_version_in_use() {}
