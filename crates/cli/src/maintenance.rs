//! `self`: shell completion and updates.

use crate::{Color, arguments, console, shared::print};
use cam_recorder_events::{Failure, Outcome};
use clap::{Args, CommandFactory, Subcommand, ValueEnum};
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

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ShellName {
    Bash,
    Zsh,
    Fish,
    #[value(name = "powershell")]
    PowerShell,
}

impl From<ShellName> for clap_complete::Shell {
    fn from(shell: ShellName) -> Self {
        match shell {
            ShellName::Bash => Self::Bash,
            ShellName::Zsh => Self::Zsh,
            ShellName::Fish => Self::Fish,
            ShellName::PowerShell => Self::PowerShell,
        }
    }
}

pub(crate) fn run<P: CommandFactory>(arguments: &Arguments) -> ExitCode {
    match arguments.command {
        Command::Completion { shell } => print(&completion::<P>(shell)),
        Command::Update => update::<P>(),
    }
}

fn completion<P: CommandFactory>(shell: ShellName) -> String {
    let mut command = arguments::command::<P>();
    let name = command.get_name().to_owned();
    let mut code = Vec::new();
    let generator = clap_complete::Shell::from(shell);
    clap_complete::generate(generator, &mut command, &name, &mut code);
    let code = String::from_utf8_lossy(&code);
    match shell {
        // clap_complete 4.6.12 has two spellings for a program with a hyphen,
        // so that the code would complete the commands but not their options.
        ShellName::Bash => {
            let [wrong, right] = ["__subcmd__", "__"].map(|hyphen| name.replace('-', hyphen));
            code.replace(&wrong, &right)
        }
        ShellName::Zsh | ShellName::Fish | ShellName::PowerShell => code.into_owned(),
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
