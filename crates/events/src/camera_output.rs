use crate::one_line;

/// One text must not fill a terminal or the queue of a status stream.
const SHOWN_LINES: usize = 100;
const PREFIX: &str = "Camera program: ";

/// What the camera program printed, as lines for stderr without the last line
/// end, or nothing if it printed only white space.
///
/// Each line names its origin, because the library of the camera vendor writes
/// messages that look like those of the recorder. Of a long text the end is
/// shown, which is closest to the failure.
pub fn camera_output(text: &str) -> Option<String> {
    let lines: Vec<_> = text
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .collect();
    let omitted = lines.len().saturating_sub(SHOWN_LINES);
    let note = (omitted > 0).then(|| format!("{PREFIX}({omitted} earlier lines left out)"));
    let shown = lines[omitted..]
        .iter()
        .map(|line| format!("{PREFIX}{}", one_line(line)));
    let shown: Vec<_> = note.into_iter().chain(shown).collect();
    (!shown.is_empty()).then(|| shown.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_line_names_its_origin_and_cannot_control_the_terminal() {
        assert_eq!(
            camera_output("NOTICE opened\r\n\n\x1b[2Jboard 0\n").unwrap(),
            "Camera program: NOTICE opened\nCamera program: \\u{1b}[2Jboard 0"
        );
        assert_eq!(camera_output(" \n\r\n"), None);
    }

    #[test]
    fn the_end_of_a_long_text_is_shown() {
        let text: String = (1..=103).map(|line| format!("line {line}\n")).collect();
        let shown = camera_output(&text).unwrap();
        let lines: Vec<_> = shown.lines().collect();
        assert_eq!(lines.len(), 101);
        assert_eq!(lines[0], "Camera program: (3 earlier lines left out)");
        assert_eq!(lines[1], "Camera program: line 4");
        assert_eq!(lines[100], "Camera program: line 103");
    }
}
