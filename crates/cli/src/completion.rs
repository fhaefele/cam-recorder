//! The code that completes the arguments of a program in a shell.
//!
//! clap_complete 4.6.12 writes it from the command tree. What it gets wrong for
//! these programs is corrected here. The tests ask the real shells, so that a
//! later version with another text cannot go unnoticed.

use clap::{Command, ValueEnum};
use clap_complete::{Shell, generate};

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum ShellName {
    Bash,
    Zsh,
    Fish,
    #[value(name = "powershell")]
    PowerShell,
}

pub(crate) fn code(shell: ShellName, command: &Command) -> String {
    // The generator also offers commands that the help does not show.
    let offered = command.get_subcommands().filter(|own| !own.is_hide_set());
    let offered: Vec<_> = offered.cloned().collect();
    let command = &without_commands(command)
        .subcommands(&offered)
        // It takes any words, for which shells would offer files or all programs.
        .mut_subcommands(|own| match own.get_name() {
            "help" => with_topics(&own, &offered),
            _ => own,
        });
    match shell {
        ShellName::Bash => bash(command),
        ShellName::Zsh => zsh(command),
        ShellName::Fish => fish(command),
        ShellName::PowerShell => generated(Shell::PowerShell, command.clone()),
    }
}

/// The `help` command as if its topics were commands of its own.
fn with_topics(help: &Command, commands: &[Command]) -> Command {
    fn topic(command: &Command) -> Command {
        with_about(empty(command), command).subcommands(command.get_subcommands().map(topic))
    }
    // Not `help` itself, because fish would take the command for its own topic.
    let topics = commands
        .iter()
        .filter(|own| own.get_name() != help.get_name());
    with_about(without_positionals(help), help).subcommands(topics.map(topic))
}

fn with_about(copy: Command, command: &Command) -> Command {
    match command.get_about() {
        Some(about) => copy.about(about.clone()),
        None => copy,
    }
}

fn generated(shell: Shell, mut command: Command) -> String {
    let name = command.get_name().to_owned();
    let mut code = Vec::new();
    generate(shell, &mut command, name, &mut code);
    String::from_utf8_lossy(&code).into_owned()
}

/// Two spellings of a name with a hyphen would complete the commands but not
/// their options. For `--color=al`, bash gives the three words `--color`, `=` and
/// `al`.
fn bash(command: &Command) -> String {
    let name = command.get_name();
    let [wrong, right] = ["__subcmd__", "__"].map(|hyphen| name.replace('-', hyphen));
    generated(Shell::Bash, command.clone())
        .replace(&wrong, &right)
        .replacen(
            "    prev=\"$3\"\n",
            "    prev=\"$3\"\n    [[ $prev == = ]] && prev=\"${COMP_WORDS[COMP_CWORD-2]}\"\n",
            1,
        )
}

/// A program that takes a command or files would look for the command behind the
/// first file. So the code is written for the commands alone. Its first word can
/// also be a file, and everything after a file is completed as if there were no
/// commands.
fn zsh(command: &Command) -> String {
    const ARGUMENTS: &str = "_arguments \"${_arguments_options[@]}\"";
    const ARGUMENTS_END: &str = "&& ret=0\n";
    const COMMANDS_END: &str = "        esac\n    ;;\nesac\n}\n";
    if !takes_files(command) {
        return generated(Shell::Zsh, command.clone());
    }
    let name = command.get_name();
    let files = generated(Shell::Zsh, without_commands(command));
    let after_a_file = files
        .find(ARGUMENTS)
        .map(|start| &files[start..])
        .and_then(|rest| rest.split_once(ARGUMENTS_END))
        .map_or("", |(arguments, _)| arguments)
        // With two colons, nothing but files would follow the second one.
        .replace("'*::", "'*:");
    generated(Shell::Zsh, without_positionals(command))
        .replacen(
            &format!("\":: :_{name}_commands\""),
            &format!("\":: :_{name}_commands_or_files\""),
            1,
        )
        .replacen(
            COMMANDS_END,
            &format!(
                "(*)\n{after_a_file}{ARGUMENTS_END};;\n{COMMANDS_END}\n\
                 _{name}_commands_or_files() {{\n    \
                 _alternative 'commands:command:_{name}_commands' 'files:file:_files'\n}}\n"
            ),
            1,
        )
}

/// Whether the program can also be used without one of its commands.
fn takes_files(command: &Command) -> bool {
    command.has_subcommands() && command.get_positionals().next().is_some()
}

fn without_positionals(command: &Command) -> Command {
    let options = command.get_arguments().filter(|own| !own.is_positional());
    empty(command)
        .args(options.cloned())
        .subcommands(command.get_subcommands().cloned())
}

fn without_commands(command: &Command) -> Command {
    empty(command).args(command.get_arguments().cloned())
}

/// The tree already has its own flags for help and version.
fn empty(command: &Command) -> Command {
    Command::new(command.get_name().to_owned())
        .version(command.get_version().unwrap_or_default().to_owned())
        .disable_help_flag(true)
        .disable_help_subcommand(true)
        .disable_version_flag(true)
}

/// Three things are missing: the values of an argument without a name, those of
/// an option before the command, because the option without its value counts as
/// wrong, and the options behind a file, which counts as a command.
fn fish(command: &Command) -> String {
    const WRONG: &str = " -- $cmd 2>/dev/null\n    or return\n";
    let name = command.get_name();
    let function = name.replace('-', "_");
    let parse = format!("argparse -s (__fish_{function}_global_optspecs) -- $cmd 2>/dev/null");
    let mut code = generated(Shell::Fish, command.clone()).replacen(
        WRONG,
        &format!(
            " -- $cmd 2>/dev/null\n    \
             or begin\n        set -e cmd[-1]\n        {parse}\n    end\n    or return\n"
        ),
        1,
    );
    if takes_files(command) {
        let commands: Vec<_> = command.get_subcommands().map(Command::get_name).collect();
        let commands = commands.join(" ");
        for option in ["-s", "-l"] {
            code = code.replace(
                &format!("\"__fish_{function}_needs_command\" {option} "),
                &format!("\"not __fish_{function}_using_subcommand {commands}\" {option} "),
            );
        }
    }
    for first in command.get_subcommands() {
        let condition = format!("__fish_{function}_using_subcommand {}", first.get_name());
        code.extend(fish_values(name, &condition, first));
        for second in first.get_subcommands() {
            let condition = format!(
                "{condition}; and __fish_seen_subcommand_from {}",
                second.get_name()
            );
            code.extend(fish_values(name, &condition, second));
        }
    }
    code
}

fn fish_values(program: &str, condition: &str, command: &Command) -> Option<String> {
    let values = command
        .get_positionals()
        .flat_map(|argument| argument.get_possible_values());
    let values: Vec<_> = values.map(|value| value.get_name().to_owned()).collect();
    let values = values.join(" ");
    (!values.is_empty()).then(|| {
        format!(
            "complete -c {program} -n \"{condition}; \
             and not __fish_seen_subcommand_from {values}\" -f -a \"{values}\"\n"
        )
    })
}
