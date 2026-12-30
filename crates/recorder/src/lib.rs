//! The commands of `cam-recorder`.
//!
//! [`run`] reads the arguments, does everything that needs no camera, and prints
//! the results. The work with cameras is behind the trait [`Cameras`], so that
//! the commands, their output and their exit codes work the same for real and
//! for simulated cameras. [`ConnectedCameras`] are the real ones.
//!
//! | Command | Without cameras | With [`Cameras`] |
//! | --- | --- | --- |
//! | `list` | prints the inventory | [`Cameras::inventory`] |
//! | `check` | session TOML, timing, memory, disk and output directory | [`Cameras::compare`] |
//! | `record` | session TOML, timing, terminal, delivery of the events | [`Cameras::record`] |
//!
//! `inspect`, `self` and `help` are those of `cam-recorder-viewer`.
#![deny(clippy::print_stdout, clippy::print_stderr)]

mod cameras;
mod check;
mod debug;
mod hardware;
mod inventory;
mod list;
mod record;
mod session;

pub use cameras::{
    Cameras, Controls, DiscoveryError, FinishedSession, RecordError, RecordProblem, Searched,
};
pub use check::{Comparison, HardwareFindings, required_comparisons};
pub use hardware::ConnectedCameras;
pub use inventory::{
    Board, Camera, Capabilities, FrameTriggerCapabilities, GpioRouting, Inventory, NumericRange,
};

use cam_recorder_cli::{
    SharedCommand, keep_version_in_use, parse, refuse_too_large_files, version,
};
use clap::{Parser, Subcommand};
use std::{ffi::OsString, process::ExitCode};

/// Find, check and record synchronised cameras, and inspect their recordings
#[derive(Parser)]
#[command(name = "cam-recorder", version = version(), after_long_help = EXAMPLES)]
struct Program {
    #[command(subcommand)]
    command: Command,
}

const EXAMPLES: &str = "\
Examples:
  cam-recorder list
  cam-recorder check --config session.toml
  cam-recorder record --config session.toml
  cam-recorder inspect recording.h5 --json
  cam-recorder inspect session-directory/";

#[derive(Subcommand)]
enum Command {
    List(list::Arguments),
    Check(check::Arguments),
    Record(record::Arguments),
    /// Exercise the recorder offline
    #[command(subcommand)]
    Debug(debug::Command),
    #[command(flatten)]
    Shared(SharedCommand),
}

/// Runs the command that the arguments ask for, without the name of the program
/// among them, and returns its exit code.
///
/// The process has to end with that code. After `record` it is ended within 5
/// seconds in any case, see
/// [`StopSignals::keep_until_exit`](cam_recorder_requests::StopSignals::keep_until_exit).
pub fn run(arguments: &[OsString], cameras: &mut impl Cameras) -> ExitCode {
    if let [role, rest @ ..] = arguments
        && role == debug::HELPER
    {
        return debug::helper(rest);
    }
    // Every command writes something.
    refuse_too_large_files();
    keep_version_in_use();
    match parse::<Program>(arguments) {
        Ok(Program { command }) => match command {
            Command::List(arguments) => list::run(&arguments, cameras),
            Command::Check(arguments) => check::run(&arguments, cameras),
            Command::Record(arguments) => record::run(&arguments, cameras),
            Command::Debug(command) => command.run(),
            Command::Shared(command) => command.run::<Program>(),
        },
        Err(exit_code) => exit_code,
    }
}
