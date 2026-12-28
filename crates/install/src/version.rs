//! What every program of cam-recorder prints for `--version`.
//!
//! ```text
//! cam-recorder-framegrabber 1.0.0
//! commit 0123456789abcdef0123456789abcdef01234567
//! sdk 5.11.10
//! ```
//!
//! Only the camera program has the last line. The commit is that of the source which
//! the program was built from, so that programs of different builds can be told
//! apart, also if they have the same version.

/// Zeros, as Git writes them for no commit, if the build did not name one. Such a
/// program fits no release.
const COMMIT: &str = match option_env!("CAM_RECORDER_COMMIT") {
    Some(commit) => commit,
    None => "0000000000000000000000000000000000000000",
};

/// The version of the program that this is a part of, without its name.
pub fn version() -> String {
    format!("{}\ncommit {COMMIT}", env!("CARGO_PKG_VERSION"))
}

/// What a program has printed about itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Printed<'a> {
    pub version: &'a str,
    pub commit: Option<&'a str>,
    /// The version of the Framegrabber SDK that it was built with.
    pub sdk: Option<&'a str>,
}

impl<'a> Printed<'a> {
    /// Reads the output of the program `name`, or `None` if it is another one. Lines
    /// of others are ignored, because the library of the vendor prints some.
    pub fn read(output: &'a str, name: &str) -> Option<Self> {
        let value = |key: &str| {
            let mut lines = output.lines();
            let value = lines.find_map(|line| line.strip_prefix(key)?.strip_prefix(' '))?;
            Some(value.trim()).filter(|value| !value.is_empty())
        };
        Some(Self {
            version: value(name)?,
            commit: value("commit"),
            sdk: value("sdk"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_is_recognised_by_its_own_name() {
        let output = "a library starts\ncam-recorder-viewer 1.2.3\ncommit abc\nsdk \n";
        let printed = Printed::read(output, "cam-recorder-viewer").unwrap();
        assert_eq!(printed.version, "1.2.3");
        assert_eq!((printed.commit, printed.sdk), (Some("abc"), None));
        assert_eq!(Printed::read(output, "cam-recorder"), None);
    }

    #[test]
    fn a_program_can_read_what_it_prints() {
        let output = format!("cam-recorder {}\n", version());
        let printed = Printed::read(&output, "cam-recorder").unwrap();
        assert_eq!(printed.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(printed.commit.map(str::len), Some(40));
    }
}
