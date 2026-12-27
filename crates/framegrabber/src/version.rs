//! What this program was built from.

/// The answer to `--version`. The installer compares the lines with those of the recorder.
pub fn text() -> String {
    describe(
        option_env!("CAM_RECORDER_COMMIT"),
        option_env!("CAM_RECORDER_LINKED_SDK"),
    )
}

fn describe(commit: Option<&str>, sdk: Option<&str>) -> String {
    let mut text = format!("{} {}\n", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
    for (name, value) in [("commit", commit), ("sdk", sdk)] {
        if let Some(value) = value {
            text += &format!("{name} {value}\n");
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_known_part_has_its_line() {
        let first = concat!(
            "cam-recorder-framegrabber ",
            env!("CARGO_PKG_VERSION"),
            "\n"
        );
        assert_eq!(describe(None, None), first);
        assert_eq!(
            describe(Some("c0ffee"), Some("5.11.5")),
            format!("{first}commit c0ffee\nsdk 5.11.5\n")
        );
    }
}
