//! The build script finds out with this which SDK it links.

use std::path::Path;

/// The name of the vendor's directory begins with this, and its version follows.
const SDK_NAME: &str = "FramegrabberSDK";

/// The SDK tells its version only once a board is being opened. Otherwise only the name of
/// its directory has it.
pub fn sdk_version(directory: &Path) -> String {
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
