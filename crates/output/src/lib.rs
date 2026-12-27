//! Everything on disk around a recording session, except what is inside the
//! files.
//!
//! - [`check_output`] finds out whether a session can be recorded in a directory
//!   and leaves nothing behind.
//! - [`RunDirectory`] is the new directory of one run with its log and settings.
//! - [`SegmentReservation`] holds the name of a segment before its Recording
//!   Trigger is accepted. [`SegmentFile`] is its open file, which gets its final
//!   name in one step after it was verified. That step can be separated from the
//!   ones that wait for the data, see [`SyncedSegment`].
//!
//! All functions wait for the disk, but giving a synced recording its final name
//! does not wait for its data.
//!
//! # What is protected
//!
//! Directories are opened one component at a time without following symbolic
//! links and stay open for the whole run. Files are created, linked and removed
//! in the open directory. Therefore
//!
//! - a link in the path of the recording directory is refused, so resolve the
//!   links that the operator wants beforehand,
//! - a link or another directory that takes the place of a directory during the
//!   run is never followed. The files stay together in the directory that the
//!   run created, and [`RunDirectory::check_location`] reports the change,
//! - no file is ever replaced. An existing name, also that of a link which leads
//!   nowhere, makes a creation or publication fail,
//! - the final name of a recording only ever leads to the file that was written
//!   and verified through its [`SegmentFile`], whatever has its temporary name,
//! - only files and directories that this process created are removed. One that
//!   was replaced is left alone.
//!
//! The process may end at any moment. A recording then has its temporary name,
//! its final name or both, and the final name always leads to all of its data.
//! The same holds for a power failure if the disk keeps what it reports as
//! synced. A process that is killed during the probe leaves its hidden
//! directory `.cam-recorder-check-…` behind, which is safe to delete.
//!
//! # What is not protected
//!
//! - A program with the rights of the operator or of root can change, rename and
//!   delete the files at any time, also after publication. Linux cannot remove a
//!   name under the condition that it leads to a certain file. A file that takes
//!   the place of another between the check and the removal is therefore lost.
//!   For a directory this can only happen if the new one is empty. A recording
//!   that loses its final name in the moment before its temporary name is
//!   removed is lost as well, and the error says so.
//! - If a new directory is replaced by another one within the few microseconds
//!   until it is opened, the run uses the other one, and removes it if the run
//!   stays unused and it is empty. Linux cannot create and open a directory in
//!   one step. It still replaces nothing.
//! - What is said about a power failure refers to the names that the recorder
//!   gave. If another program takes the temporary or the final name away from a
//!   recording and gives it back between two steps, the name counts as synced
//!   although it may not be.
//! - A recording directory on a network file system can be changed by other
//!   computers, and the guarantees are those of its server. It can report an
//!   error although it created a file or directory. That one is empty and stays
//!   without being named in the error.
//! - The system needs `/proc`. Without it the probe fails.

mod directory;
mod probe;
mod run;
mod segment;
mod staged;
mod state;

#[cfg(test)]
mod tests;

pub use directory::{NameState, Retained};
pub use probe::{OutputAccess, OutputError, ProbeError, check_output};
pub use run::{
    KeptReason, MovedError, Removal, RemovalError, RunDirectory, RunFileError, SavedSettings,
};
pub use segment::{
    CreateError, NamedSegment, PublishError, ReserveError, SegmentFile, SegmentReservation,
    SyncedSegment,
};
pub use staged::PublishStep;
pub use state::{DataLocation, Durability, FileState, Published};
