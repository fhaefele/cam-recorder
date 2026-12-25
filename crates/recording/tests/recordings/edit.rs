//! Synthetic recordings and changes of single parts of them.

use rust_hdf5::{DatatypeMessage, H5File, H5Group, types::HBool};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

pub const RECORDING: &str = "Video/recording";
pub const CONFIGURATION: &str = "Video/recording/configuration";
pub const TRIGGER: &str = "Video/recording/recording_trigger";
pub const CAMERA_1: &str = "Video/Camera_1";

pub fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

/// A copy of a fixture that a test may change.
pub struct Copy {
    _directory: TempDir,
    pub path: PathBuf,
}

impl Copy {
    pub fn of(name: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(name);
        std::fs::write(&path, std::fs::read(fixture(name)).unwrap()).unwrap();
        Self {
            _directory: directory,
            path,
        }
    }

    pub fn edit(self, change: impl FnOnce(&H5Group)) -> Self {
        let file = H5File::open_rw(&self.path).unwrap();
        change(&file.root_group());
        file.close().unwrap();
        self
    }
}

pub trait Edit {
    fn at(&self, path: &str) -> H5Group;
    fn text(&self, name: &str, value: &str);
    fn number(&self, name: &str, value: i64);
    fn boolean(&self, name: &str, value: bool);
}

impl Edit for H5Group {
    fn at(&self, path: &str) -> H5Group {
        self.group(path).unwrap()
    }

    fn text(&self, name: &str, value: &str) {
        let mut bytes = value.as_bytes().to_vec();
        bytes.resize(value.len().max(1), 0);
        let datatype = DatatypeMessage::FixedString {
            size: bytes.len() as u32,
            padding: 1,
            charset: 1,
        };
        self.set_attr_typed(name, datatype, bytes).unwrap();
    }

    fn number(&self, name: &str, value: i64) {
        self.set_attr_numeric(name, &value).unwrap();
    }

    fn boolean(&self, name: &str, value: bool) {
        self.set_attr_numeric(name, &HBool::from(value)).unwrap();
    }
}
