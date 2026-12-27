#![deny(clippy::print_stdout, clippy::print_stderr)]

mod inspect;
mod outcome;

use clap::{CommandFactory, Parser, Subcommand};
use outcome::{Failure, Outcome};
use std::{
    io::{stderr, stdout},
    process::ExitCode,
};

/// Inspect and play camera recordings.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    Inspect(inspect::Arguments),
}

fn main() -> ExitCode {
    let (mut output, mut errors) = (stdout().lock(), stderr().lock());
    match Cli::try_parse() {
        Ok(Cli {
            command: Some(Command::Inspect(arguments)),
        }) => inspect::run(&arguments, &mut output, &mut errors),
        Ok(Cli { command: None }) => {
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
