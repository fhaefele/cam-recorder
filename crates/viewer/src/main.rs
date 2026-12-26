#![deny(clippy::print_stdout, clippy::print_stderr)]

mod browser;
mod inspect;
mod outcome;
mod play;

use clap::{CommandFactory, Parser, Subcommand};
use outcome::{Failure, Outcome};
use std::{
    io::{stderr, stdout},
    process::ExitCode,
};

/// Inspect and play camera recordings.
///
/// Recordings are played in the browser, which is opened. The address is also
/// printed, and only this machine can use it.
#[derive(Parser)]
#[command(version, args_conflicts_with_subcommands = true)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    play: play::Arguments,
}

#[derive(Subcommand)]
enum Command {
    Inspect(inspect::Arguments),
}

fn main() -> ExitCode {
    // Not locked, because threads that serve recordings can print as well.
    let (mut output, mut errors) = (stdout(), stderr());
    match Cli::try_parse() {
        Ok(Cli {
            command: Some(Command::Inspect(arguments)),
            ..
        }) => inspect::run(&arguments, &mut output, &mut errors),
        Ok(Cli {
            command: None,
            play,
        }) if !play.is_empty() => play::run(play, &mut output, &mut errors),
        Ok(Cli { .. }) => {
            let help = Cli::command().render_long_help().to_string();
            outcome::deliver_report(Outcome::Ok, help.as_bytes(), &mut output, &mut errors)
        }
        Err(message) if !message.use_stderr() => {
            let text = message.render().to_string();
            outcome::deliver_report(Outcome::Ok, text.as_bytes(), &mut output, &mut errors)
        }
        Err(message) => {
            // There are no parsed arguments that could say this.
            let machine = std::env::args_os().any(|argument| argument == "--json");
            let text = message.render().to_string();
            let text = text.strip_prefix("error: ").unwrap_or(&text);
            let failure = Failure {
                outcome: Outcome::UsageError,
                message: text.trim_end().to_owned(),
            };
            outcome::deliver_failure(&failure, machine, &mut output, &mut errors)
        }
    }
}
