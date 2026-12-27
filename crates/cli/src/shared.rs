use crate::{arguments, console, inspect, maintenance};
use clap::{Args, CommandFactory, Subcommand};
use std::process::ExitCode;

/// The commands of both programs. They work without cameras.
#[derive(Debug, Subcommand)]
pub enum SharedCommand {
    Inspect(inspect::Arguments),
    #[command(name = "self")]
    Maintenance(maintenance::Arguments),
    Help(HelpArguments),
}

/// Show the help of a command
///
/// COMMAND help and COMMAND --help show the same text.
#[derive(Debug, Args)]
pub struct HelpArguments {
    /// The command, for example `inspect` or `self completion`
    #[arg(value_name = "COMMAND")]
    topic: Vec<String>,
    #[command(flatten)]
    color: arguments::ColorArgument,
}

impl SharedCommand {
    /// Runs the command as a part of the program `P`.
    pub fn run<P: CommandFactory>(self) -> ExitCode {
        match self {
            Self::Inspect(arguments) => inspect::run(&arguments, P::command().get_name()),
            Self::Maintenance(arguments) => maintenance::run::<P>(&arguments),
            Self::Help(HelpArguments { topic, color }) => arguments::help::<P>(&topic, color.color),
        }
    }
}

/// Prints a text that is wanted as it is, for example by a shell.
pub(crate) fn print(text: &str) -> ExitCode {
    console::report(cam_recorder_events::Outcome::Ok, text)
}
