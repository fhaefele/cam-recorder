#![deny(clippy::print_stdout, clippy::print_stderr)]

mod browser;
mod play;

use cam_recorder_cli::{
    SharedCommand, UpdateArguments, keep_version_in_use, parse, refuse_too_large_files, update,
    version,
};
use clap::{Parser, Subcommand};
use std::{env, ffi::OsString, process::ExitCode};

/// Play recordings in the browser, or inspect them, without cameras
///
/// The address is printed. Only this computer can open it. Press Ctrl+C to stop.
#[derive(Parser)]
#[command(
    name = "cam-recorder-viewer",
    version = version(),
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true,
    after_long_help = EXAMPLES,
)]
struct Program {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    play: play::Arguments,
}

const EXAMPLES: &str = "\
Examples:
  cam-recorder-viewer recording.h5
  cam-recorder-viewer --directory recordings/ --watch
  cam-recorder-viewer inspect recording.h5
  cam-recorder-viewer inspect session-directory/

Write ./ before the name of a file that is also the name of a command, as in ./inspect.";

#[derive(Subcommand)]
enum Command {
    #[command(flatten)]
    Shared(SharedCommand),
    /// Short for `self update`
    Update(UpdateArguments),
}

fn main() -> ExitCode {
    // Every command writes something.
    refuse_too_large_files();
    keep_version_in_use();
    let arguments: Vec<OsString> = env::args_os().skip(1).collect();
    let program = match parse::<Program>(&arguments) {
        Ok(program) => program,
        Err(exit_code) => return exit_code,
    };
    match program.command {
        Some(Command::Shared(command)) => command.run::<Program>(),
        Some(Command::Update(arguments)) => update::<Program>(arguments),
        None => play::run(&program.play),
    }
}
