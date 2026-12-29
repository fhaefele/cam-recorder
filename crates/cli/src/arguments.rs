//! Reading arguments, and the answers to those that ask for help or are wrong.

use crate::{console, shared::print};
use cam_recorder_events::{
    ColorChoice, Failure, Outcome, Style, json_document, one_line, usage_error_event,
};
use clap::{
    Arg, ArgAction, Args, Command, CommandFactory, Parser, ValueEnum,
    builder::{
        PathBufValueParser, StyledStr, Styles, TypedValueParser,
        styling::{AnsiColor, Style as TextStyle},
    },
};
use std::{
    env,
    ffi::{OsStr, OsString},
    io::{self, IsTerminal},
    path::{Component, PathBuf},
    process::ExitCode,
};

/// Longer lines are hard to read, however wide the terminal is.
const WIDEST_HELP: usize = 100;

/// The value of `--color`, as in [`ColorChoice`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum Color {
    #[default]
    Auto,
    Always,
    Never,
}

impl From<Color> for ColorChoice {
    fn from(color: Color) -> Self {
        match color {
            Color::Auto => Self::Auto,
            Color::Always => Self::Always,
            Color::Never => Self::Never,
        }
    }
}

/// `--color`, for commands that print something for people.
#[derive(Clone, Copy, Debug, Args)]
pub struct ColorArgument {
    /// Colour of text for people. auto: on a terminal, unless NO_COLOR is set or TERM is dumb
    #[arg(long, value_enum, value_name = "WHEN", default_value_t)]
    pub color: Color,
}

/// Reads a path. A leading `~` is the home directory, because not every shell
/// replaces it in `--config=~/session.toml`. Without a known home directory it
/// stays as it is.
pub fn path() -> impl TypedValueParser<Value = PathBuf> {
    PathBufValueParser::new().map(|path| {
        let mut parts = path.components();
        if parts.next() != Some(Component::Normal("~".as_ref())) {
            return path;
        }
        match home() {
            Some(home) => home.join(parts.as_path()),
            None => path,
        }
    })
}

/// `$HOME` as in a shell. The standard library would ask for the user next, and
/// a directory service can keep that waiting while no signal is handled yet.
#[cfg(unix)]
fn home() -> Option<PathBuf> {
    let home = env::var_os("HOME").filter(|home| !home.is_empty());
    home.map(PathBuf::from)
}

#[cfg(not(unix))]
fn home() -> Option<PathBuf> {
    env::home_dir()
}

/// Reads the arguments of the program, without its name.
///
/// If they ask for help or the version, or if they are wrong, the answer is
/// printed and the result is the exit code. No argument at all asks for help.
pub fn parse<P: Parser>(arguments: &[OsString]) -> Result<P, ExitCode> {
    let command = command::<P>();
    if arguments.is_empty() {
        return Err(help::<P>(&[], Color::Auto));
    }
    let arguments = help_first(arguments, &command);
    let wish = Wish::of(&arguments, &command);
    // Only an answer needs the width of the terminal, which can take long to
    // tell it. A command that can run must not wait for that.
    let read = |mut command: Command| {
        let matches = command.try_get_matches_from_mut(&arguments)?;
        P::from_arg_matches(&matches).map_err(|error| error.format(&mut command))
    };
    if let Ok(parsed) = read(command.clone()) {
        return Ok(parsed);
    }
    let error = match read(fitted(command)) {
        Ok(parsed) => return Ok(parsed),
        Err(error) => error,
    };
    Err(if error.use_stderr() {
        wish.refuse(&error)
    } else {
        print(&styled(&error.render(), console::style(wish.color)))
    })
}

/// The command tree of the program, with the same look and the same help and
/// version flags everywhere.
pub(crate) fn command<P: CommandFactory>() -> Command {
    let heading = AnsiColor::Yellow.on_default();
    let literal = AnsiColor::Cyan.on_default().bold();
    let placeholder: TextStyle = AnsiColor::Cyan.on_default();
    let command = uniform(P::command());
    // Help and usage show it, although it is not among the arguments.
    let name = command.get_name().to_owned();
    command
        .bin_name(name)
        .no_binary_name(true)
        .styles(
            Styles::styled()
                .header(heading.bold())
                .usage(heading.bold())
                .literal(literal)
                .placeholder(placeholder),
        )
        .max_term_width(WIDEST_HELP)
}

/// Wraps the help for the terminal that shows it.
fn fitted(command: Command) -> Command {
    if io::stdout().is_terminal() {
        command
    } else {
        // Zero means that the text is not wrapped.
        command.term_width(0)
    }
}

fn uniform(command: Command) -> Command {
    let flag = |name, letter, action, help| {
        Arg::new(name)
            .short(letter)
            .long(name)
            .action(action)
            .help(help)
            .help_heading("General")
    };
    let has_version = command.get_version().is_some();
    let command = command
        // Equal numbers mean the order of the alphabet.
        .display_order(0)
        .mut_args(|argument| argument.display_order(0))
        // An alias can set an option that the operator then sets differently.
        .args_override_self(true)
        // Otherwise a missing command would print the whole help as an error.
        .arg_required_else_help(false)
        .disable_help_flag(true)
        .disable_help_subcommand(true)
        .disable_version_flag(true)
        .arg(flag(
            "help",
            'h',
            ArgAction::Help,
            "Show help (-h for a summary)",
        ))
        .mut_subcommands(uniform);
    if has_version {
        let help = "Show the installed version";
        command.arg(flag("version", 'V', ArgAction::Version, help))
    } else {
        command
    }
}

/// Prints the help of the program or of the command that `topic` leads to.
pub(crate) fn help<P: CommandFactory>(topic: &[String], color: Color) -> ExitCode {
    let mut root = fitted(command::<P>());
    // Tells every command its full name.
    root.build();
    // The recorder keeps the old update spelling outside its command tree.
    // The viewer still has a separate, advertised update command.
    let mut shown = if topic.first().is_some_and(|part| part == "update")
        && root.get_name() == "cam-recorder"
    {
        root.find_subcommand_mut("self")
            .expect("recorder maintenance commands")
    } else {
        &mut root
    };
    for (index, name) in topic.iter().enumerate() {
        match shown.find_subcommand_mut(name) {
            Some(command) => shown = command,
            None => {
                let unknown = topic[..=index].join(" ");
                let failure = usage_failure(&format!("unknown help topic: {unknown}"));
                return console::fail(&failure, false, color);
            }
        }
    }
    print(&styled(&shown.render_long_help(), console::style(color)))
}

/// Turns `COMMAND help` into `help COMMAND`.
fn help_first(arguments: &[OsString], command: &Command) -> Vec<OsString> {
    let mut arguments = arguments.to_vec();
    // Normalize only the recorder command. The viewer can take a path
    // called update after a separator, and advertises its own shortcut.
    if command.get_name() == "cam-recorder" {
        match arguments.as_slice() {
            [separator, command, ..] if separator == "--" && command == "update" => {
                arguments[0] = "self".into();
            }
            [command, ..] if command == "update" => arguments.insert(0, "self".into()),
            _ => {}
        }
    }
    let mut command = command;
    let mut depth = 0;
    while let Some(next) = arguments.get(depth)
        && next != "help"
        && let Some(found) = command.find_subcommand(next)
    {
        command = found;
        depth += 1;
    }
    if depth > 0 && arguments.get(depth).is_some_and(|next| next == "help") {
        arguments[..=depth].rotate_right(1);
    }
    arguments
}

fn styled(text: &StyledStr, style: Style) -> String {
    if style.has_color() {
        text.ansi().to_string()
    } else {
        text.to_string()
    }
}

/// How to answer arguments that are wrong or ask for help. In that case there
/// are no parsed ones that could tell.
#[derive(Debug, PartialEq, Eq)]
struct Wish {
    color: Color,
    answer: Answer,
}

#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Text,
    /// Nothing on stdout, where only the exact session TOML may go.
    ErrorsOnly,
    Document,
    /// One line, like everything else that the command prints.
    Event,
}

impl Wish {
    fn of(arguments: &[OsString], command: &Command) -> Self {
        let end = arguments.iter().position(|argument| argument == "--");
        let arguments = &arguments[..end.unwrap_or(arguments.len())];
        let has = |flag: &str| arguments.iter().any(|argument| argument == flag);
        let invoked = arguments
            .first()
            .and_then(|name| command.find_subcommand(name));
        // Older clients used option prefixes. Clap still rejects the option.
        // Match their requested error format only within the invoked command.
        let requests = |flag: &str| {
            let Some(invoked) = invoked else { return false };
            arguments.iter().skip(1).any(|word| {
                let Some(word) = word.to_str().and_then(|s| s.strip_prefix("--")) else {
                    return false;
                };
                let name = word.split('=').next().unwrap_or_default();
                if name.is_empty() || !flag.starts_with(name) {
                    return false;
                }
                let mut matches = invoked
                    .get_arguments()
                    .filter_map(Arg::get_long)
                    .filter(|option| option.starts_with(name));
                matches.next() == Some(flag) && matches.next().is_none()
            })
        };
        // Keep exact --json diagnostics even when parsing fails before
        // reaching a command, as older versions of the recorder did.
        let command = arguments
            .iter()
            .find_map(|name| command.find_subcommand(name));
        let streams = command.is_some_and(|command| command.get_name() == "record");
        let exact_toml = has("--effective-toml")
            && command.is_some_and(|command| {
                command
                    .get_arguments()
                    .any(|arg| arg.get_long() == Some("effective-toml"))
            });
        let answer = if exact_toml || requests("effective-toml") {
            Answer::ErrorsOnly
        } else if !has("--json") && !requests("json") {
            Answer::Text
        } else if streams {
            Answer::Event
        } else {
            Answer::Document
        };
        Self {
            color: color_in(arguments),
            answer,
        }
    }

    fn refuse(&self, error: &clap::Error) -> ExitCode {
        let (usage, message) = explain(&error.render().to_string());
        let line = usage_failure(&message);
        // Programs get the message alone.
        let failure = Failure {
            label: message,
            reason: None,
            ..line.clone()
        };
        let document = match self.answer {
            Answer::Text => {
                if let Some(usage) = usage {
                    let _ = console::tell(&format!("Usage: {usage}\n"));
                }
                return console::fail(&line, false, self.color);
            }
            Answer::ErrorsOnly => return console::fail(&line, false, self.color),
            Answer::Document | Answer::Event => {
                let is_told = console::tell(&one_line(&line.to_string())).is_ok();
                if self.answer == Answer::Event {
                    usage_error_event(&failure, is_told)
                } else {
                    json_document(&failure)
                }
            }
        };
        console::report(failure.outcome, &document)
    }
}

fn usage_failure(message: &str) -> Failure {
    Failure::new(Outcome::UsageError, "Error", message)
}

/// The last valid value of `--color`.
fn color_in(arguments: &[OsString]) -> Color {
    let value = |(index, argument): (usize, &OsString)| -> Option<Color> {
        let value: &OsStr = if argument == "--color" {
            arguments.get(index + 1)?
        } else {
            argument.to_str()?.strip_prefix("--color=")?.as_ref()
        };
        Color::from_str(value.to_str()?, false).ok()
    };
    let mut colors = arguments.iter().enumerate().filter_map(value);
    colors.next_back().unwrap_or_default()
}

/// Takes the usage and the message in one line out of a text like
///
/// ```text
/// error: the following required arguments were not provided:
///   --config <PATH>
///
/// Usage: cam-recorder check --config <PATH>
///
/// For more information, try '--help'.
/// ```
///
/// A hint in a paragraph of its own follows the message after a semicolon.
fn explain(rendered: &str) -> (Option<String>, String) {
    let one_line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = match rendered.rsplit_once("\n\nFor more information") {
        Some((text, _)) => text,
        None => rendered,
    };
    let (message, usage) = match text.rsplit_once("\n\nUsage: ") {
        Some((message, usage)) => (message, Some(one_line(usage))),
        None => (text, None),
    };
    let message = message.strip_prefix("error: ").unwrap_or(message);
    let paragraphs: Vec<_> = message.split("\n\n").map(one_line).collect();
    (usage, paragraphs.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Subcommand;

    #[derive(Debug, Parser)]
    #[command(name = "synthetic", version = "7.8.9")]
    struct Synthetic {
        #[command(subcommand)]
        command: Commands,
    }

    #[derive(Debug, Subcommand)]
    enum Commands {
        Exact {
            #[arg(long)]
            effective_toml: bool,
        },
        Record {
            #[arg(long, value_parser = path())]
            config: PathBuf,
        },
        Outer {
            #[command(subcommand)]
            command: Inner,
        },
    }

    #[derive(Debug, Subcommand)]
    enum Inner {
        Deep { file: Option<PathBuf> },
    }

    fn words(line: &str) -> Vec<OsString> {
        line.split_whitespace().map(Into::into).collect()
    }

    fn wish(line: &str) -> Wish {
        Wish::of(&words(line), &command::<Synthetic>())
    }

    #[test]
    fn the_command_tree_is_sound() {
        command::<Synthetic>().debug_assert();
    }

    #[test]
    fn wrong_arguments_still_say_how_to_answer() {
        let expected = |color, answer| Wish { color, answer };
        for (line, color, answer) in [
            ("record --json", Color::Auto, Answer::Event),
            ("--json record", Color::Auto, Answer::Event),
            ("outer --json record", Color::Auto, Answer::Document),
            ("outer -- --json", Color::Auto, Answer::Text),
            (
                "exact --json --effective-toml",
                Color::Auto,
                Answer::ErrorsOnly,
            ),
            // It belongs to another command.
            ("record --json --effective-toml", Color::Auto, Answer::Event),
            (
                "outer --json --effective-toml",
                Color::Auto,
                Answer::Document,
            ),
            // The value of an option of the program is no command.
            ("--port 7 record --json", Color::Auto, Answer::Event),
            (
                "outer --color=always --color never",
                Color::Never,
                Answer::Text,
            ),
            ("outer --color=red", Color::Auto, Answer::Text),
            ("outer --color", Color::Auto, Answer::Text),
        ] {
            assert_eq!(wish(line), expected(color, answer), "{line}");
        }
    }

    #[test]
    fn help_after_a_command_asks_for_the_help_of_that_command() {
        let moved = |line| help_first(&words(line), &command::<Synthetic>());
        assert_eq!(moved("record help"), words("help record"));
        assert_eq!(moved("outer deep help -x"), words("help outer deep -x"));
        assert_eq!(moved("outer help deep"), words("help outer deep"));
        assert_eq!(moved("help record"), words("help record"));
        // A file with this name needs `./help`.
        assert_eq!(moved("outer deep ./help"), words("outer deep ./help"));
        assert_eq!(moved("record --config help"), words("record --config help"));
    }

    #[test]
    fn a_leading_tilde_is_the_home_directory() {
        let home = env::home_dir().unwrap();
        let config = |path: &str| {
            let matches = command::<Synthetic>()
                .try_get_matches_from(["record", "--config", path])
                .unwrap();
            let (_, record) = matches.subcommand().unwrap();
            record.get_one::<PathBuf>("config").unwrap().clone()
        };
        assert_eq!(config("~/a/b.toml"), home.join("a/b.toml"));
        assert_eq!(config("~"), home.join(""));
        for unchanged in ["./~/a", "~other/a", "a/~", "/~/a"] {
            assert_eq!(config(unchanged), PathBuf::from(unchanged));
        }
    }

    #[test]
    fn an_explanation_is_one_line() {
        let error = |line| {
            let error = command::<Synthetic>().try_get_matches_from(words(line));
            explain(&error.unwrap_err().render().to_string())
        };
        assert_eq!(
            error("record"),
            (
                Some("synthetic record --config <CONFIG>".into()),
                "the following required arguments were not provided: --config <CONFIG>".into()
            )
        );
        let (_, message) = error("record --confg x");
        assert!(
            message.starts_with("unexpected argument '--confg' found; tip: "),
            "{message}"
        );
        assert!(message.contains("'--config'"));
    }
}
