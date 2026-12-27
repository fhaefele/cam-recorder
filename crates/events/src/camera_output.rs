//! Lines for people on stderr that nothing depends on.

use crate::one_line;
use std::borrow::Cow;

/// One text must not fill a terminal.
const SHOWN_LINES: usize = 100;
const SHOWN_CHARS: usize = 1000;
const PREFIX: &str = "Camera program: ";

/// The camera program's messages for stderr. Verbose reports include all
/// levels. Otherwise only a failure needs diagnostics, without routine notices.
///
/// Each line names its origin, because the library of the camera vendor writes
/// messages that look like those of the recorder. Of a long text the end is
/// shown, which is closest to the failure.
pub fn camera_output(text: &str, verbose: bool, failed: bool) -> Option<String> {
    let CameraLines { omitted, shown } = CameraLines::of(text, verbose, failed);
    let note = (omitted > 0).then(|| left_out(omitted));
    let lines: Vec<_> = note.into_iter().chain(shown).collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

pub(crate) struct CameraLines {
    /// How many lines before the others are not shown.
    pub omitted: u64,
    pub shown: Vec<String>,
}

impl CameraLines {
    pub fn of(text: &str, verbose: bool, failed: bool) -> Self {
        if !verbose && !failed {
            return Self {
                omitted: 0,
                shown: vec![],
            };
        }
        let lines: Vec<_> = text
            .lines()
            .map(str::trim_end)
            .filter(|line| !line.is_empty() && (verbose || !is_notice(line)))
            .collect();
        let omitted = lines.len().saturating_sub(SHOWN_LINES);
        let shown = lines[omitted..].iter();
        Self {
            omitted: omitted as u64,
            shown: shown
                .map(|line| format!("{PREFIX}{}", bounded_line(line)))
                .collect(),
        }
    }
}

/// The vendor can put a timestamp or a component before the severity.
fn is_notice(line: &str) -> bool {
    let prefix = &line[..line.floor_char_boundary(256)];
    prefix
        .split(|c: char| !c.is_ascii_alphanumeric())
        .find(|word| matches!(*word, "NOTICE" | "ERROR" | "WARNING" | "FATAL"))
        == Some("NOTICE")
}

/// Escapes a text and cuts it.
pub(crate) fn bounded_line(text: &str) -> String {
    one_line(&cut(text, SHOWN_CHARS)).into_owned()
}

/// Cuts a text without looking at the rest of a very long one.
pub(crate) fn cut(text: &str, chars: usize) -> Cow<'_, str> {
    match text.char_indices().nth(chars) {
        None => text.into(),
        Some((end, _)) => format!("{}... ({} more bytes)", &text[..end], text.len() - end).into(),
    }
}

/// Says that lines are missing here, because there were too many or because
/// they were not read in time.
pub(crate) fn left_out(lines: u64) -> String {
    let noun = if lines == 1 { "line" } else { "lines" };
    format!("({lines} {noun} left out here)")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_line_names_its_origin_and_cannot_control_the_terminal() {
        assert_eq!(
            camera_output("NOTICE opened\r\n\n\x1b[2Jboard 0\n", true, false).unwrap(),
            "Camera program: NOTICE opened\nCamera program: \\u{1b}[2Jboard 0"
        );
        assert_eq!(camera_output(" \n\r\n", true, false), None);
    }

    #[test]
    fn notices_do_not_push_the_failure_out_of_the_last_hundred_lines() {
        let text = format!(
            "ERROR: expected NOTICE level\n{}",
            "12:04 [camera] NOTICE: ok\n".repeat(150)
        );
        assert_eq!(camera_output(&text, false, false), None);
        assert_eq!(
            camera_output(&text, false, true).unwrap(),
            "Camera program: ERROR: expected NOTICE level"
        );
    }

    #[test]
    fn the_end_of_a_long_text_is_shown() {
        let text: String = (1..=103).map(|line| format!("line {line}\n")).collect();
        let shown = camera_output(&text, false, true).unwrap();
        let lines: Vec<_> = shown.lines().collect();
        assert_eq!(lines.len(), 101);
        assert_eq!(lines[0], "(3 lines left out here)");
        assert_eq!(lines[1], "Camera program: line 4");
        assert_eq!(lines[100], "Camera program: line 103");
    }

    #[test]
    fn a_long_line_is_cut_between_two_characters() {
        let shown = camera_output(&"é\t".repeat(1500), true, false).unwrap();
        let rest = shown.strip_prefix(&format!("Camera program: {}", "é\\t".repeat(500)));
        assert_eq!(rest.unwrap(), "... (2999 more bytes)");
        let fits = "é".repeat(1000);
        assert_eq!(bounded_line(&fits), fits);
    }
}
