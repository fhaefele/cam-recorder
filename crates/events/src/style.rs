use std::{borrow::Cow, env, ffi::OsStr, fmt::Write, io::IsTerminal};

/// The value of `--color`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorChoice {
    /// Colour on a terminal, unless `NO_COLOR` is set or `TERM` is `dumb`.
    #[default]
    Auto,
    Always,
    Never,
}

/// Whether the text for one stream is coloured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Style {
    color: bool,
}

/// What a part of a text means, which decides its colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Section,
    Info,
    Success,
    Warning,
    Error,
}

impl Style {
    pub const PLAIN: Self = Self { color: false };

    pub fn for_stream(choice: ColorChoice, stream: &impl IsTerminal) -> Self {
        Self::decide(
            choice,
            stream.is_terminal(),
            env::var_os("NO_COLOR").as_deref(),
            env::var_os("TERM").as_deref(),
        )
    }

    fn decide(
        choice: ColorChoice,
        is_terminal: bool,
        no_color: Option<&OsStr>,
        term: Option<&OsStr>,
    ) -> Self {
        let color = match choice {
            ColorChoice::Always => true,
            ColorChoice::Never => false,
            ColorChoice::Auto => {
                is_terminal && no_color.is_none() && term.is_none_or(|term| term != "dumb")
            }
        };
        Self { color }
    }

    pub fn has_color(self) -> bool {
        self.color
    }

    pub fn paint(self, role: Role, text: &str) -> String {
        if !self.color || text.is_empty() {
            return text.into();
        }
        let code = match role {
            Role::Section | Role::Warning => 33,
            Role::Info => 36,
            Role::Success => 32,
            Role::Error => 31,
        };
        format!("\x1b[{code}m{text}\x1b[0m")
    }
}

/// Escapes control characters. A path or a message of the camera software must
/// neither start a new line nor change the state of the terminal.
pub fn one_line(text: &str) -> Cow<'_, str> {
    if !text.contains(char::is_control) {
        return text.into();
    }
    let mut line = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if c.is_control() {
            write!(line, "{}", c.escape_default()).expect("a string accepts every write");
        } else {
            line.push(c);
        }
    }
    line.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_needs_a_terminal_that_wants_it() {
        let auto = |terminal, no_color: Option<&str>, term: Option<&str>| {
            let (no_color, term) = (no_color.map(OsStr::new), term.map(OsStr::new));
            Style::decide(ColorChoice::Auto, terminal, no_color, term).color
        };
        assert!(auto(true, None, Some("xterm")));
        assert!(auto(true, None, None));
        assert!(!auto(false, None, Some("xterm")));
        assert!(!auto(true, Some("1"), Some("xterm")));
        assert!(!auto(true, Some(""), Some("xterm")));
        assert!(!auto(true, None, Some("dumb")));
        let no_color = Some(OsStr::new("1"));
        assert!(Style::decide(ColorChoice::Always, false, no_color, None).color);
        assert!(!Style::decide(ColorChoice::Never, true, None, None).color);
    }

    #[test]
    fn control_characters_cannot_reach_the_terminal() {
        assert_eq!(one_line("a\nb\x1b[2J\u{9b}é"), r"a\nb\u{1b}[2J\u{9b}é");
    }
}
