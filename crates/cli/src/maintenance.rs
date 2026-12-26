//! `self`: shell completion and updates.

use crate::{
    Color, arguments,
    completion::{self, ShellName},
    console,
    shared::print,
};
use cam_recorder_events::{Failure, Outcome};
use clap::{Args, CommandFactory, Subcommand};
use std::process::ExitCode;

/// Shell completion and updates
#[derive(Debug, Args)]
pub struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print the completion code for a shell
    ///
    /// For bash, add this line to ~/.bashrc, with the name of this program:
    ///
    ///   source <(PROGRAM self completion bash)
    #[command(verbatim_doc_comment)]
    Completion {
        #[arg(value_enum)]
        shell: ShellName,
    },
    /// Update the installed programs
    Update,
}

pub(crate) fn run<P: CommandFactory>(arguments: &Arguments) -> ExitCode {
    match arguments.command {
        Command::Completion { shell } => {
            print(&completion::code(shell, &arguments::command::<P>()))
        }
        Command::Update => update::<P>(),
    }
}

/// Says that there is nothing to update from. No release has been published.
pub fn update<P: CommandFactory>() -> ExitCode {
    let reason = concat!(
        "there is no release source yet, so nothing was changed. Build a newer version from ",
        env!("CARGO_PKG_REPOSITORY"),
    );
    let label = format!("{} self update", P::command().get_name());
    let failure = Failure::new(Outcome::UpdateFailed, label, reason);
    console::fail(&failure, false, Color::Auto)
}
