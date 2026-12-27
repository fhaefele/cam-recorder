//! What this program was built from.

use std::path::Path;

/// The name of the vendor's directory begins with this, and its version follows.
const SDK_NAME: &str = "FramegrabberSDK";

/// The answer to `--version`. The installer compares the lines with those of the recorder.
pub fn text() -> String {
    let sdk = cfg!(feature = "sdk")
        .then(|| option_env!("BASLER_FG_SDK_DIR"))
        .flatten()
        .map(|directory| sdk_version(Path::new(directory)));
    describe(option_env!("CAM_RECORDER_COMMIT"), sdk.as_deref())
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

/// The SDK tells its version only once a board is being opened. Otherwise only the name of
/// its directory has it.
fn sdk_version(directory: &Path) -> String {
    let version = |path: &Path| {
        let version = path.file_name()?.to_str()?.strip_prefix(SDK_NAME)?;
        (!version.is_empty()).then(|| version.to_owned())
    };
    let named = version(directory).or_else(|| version(&directory.canonicalize().ok()?));
    named.unwrap_or_else(|| "unknown".to_owned())
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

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

    #[test]
    fn the_directory_of_the_sdk_has_its_version() {
        let parent = tempfile::tempdir().unwrap();
        let directory = parent.path().join("FramegrabberSDK5.11.5.7");
        fs::create_dir(&directory).unwrap();
        assert_eq!(sdk_version(&directory), "5.11.5.7");
        let link = parent.path().join("current");
        symlink(&directory, &link).unwrap();
        assert_eq!(sdk_version(&link), "5.11.5.7");
        assert_eq!(sdk_version(parent.path()), "unknown");
    }
}
