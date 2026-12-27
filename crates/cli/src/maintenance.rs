//! `self`: the installation that the program belongs to, and completion.

use crate::{
    arguments,
    completion::{self, ShellName},
    shared::print,
};
use cam_recorder_install::{Maintenance, UpdateArguments};
use clap::{Args, CommandFactory, Subcommand};
use std::process::ExitCode;

/// Update, check, repair or remove the installed programs, and shell completion
#[derive(Debug, Args)]
pub struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print the completion code for a shell
    ///
    /// The installer can set this up. To do it yourself for bash, add this line to
    /// ~/.bashrc, with the name of this program:
    ///
    ///   source <(PROGRAM self completion bash)
    #[command(verbatim_doc_comment)]
    Completion {
        #[arg(value_enum)]
        shell: ShellName,
    },
    #[command(flatten)]
    Maintenance(Maintenance),
}

pub(crate) fn run<P: CommandFactory>(arguments: &Arguments) -> ExitCode {
    match &arguments.command {
        Command::Completion { shell } => {
            print(&completion::code(*shell, &arguments::command::<P>()))
        }
        Command::Maintenance(command) => maintain::<P>(command),
    }
}

/// `update`, which is short for `self update`.
pub fn update<P: CommandFactory>(arguments: UpdateArguments) -> ExitCode {
    maintain::<P>(&Maintenance::Update(arguments))
}

fn maintain<P: CommandFactory>(command: &Maintenance) -> ExitCode {
    command.run(&format!("{} self", P::command().get_name()))
}
