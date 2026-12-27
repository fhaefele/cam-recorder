//! Synthetic recordings and changes of single parts of them.

use cam_recorder_recording::Recording;
use rust_hdf5::{
    BitPad, ByteOrder, DatatypeMessage, Filter, FilterPipeline, H5Dataset, H5File, H5Group, H5Type,
    format::messages::filter::{FILTER_FLETCHER32, FILTER_SHUFFLE},
    types::HBool,
};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

pub const RECORDING: &str = "Video/recording";
pub const CONFIGURATION: &str = "Video/recording/configuration";
pub const TRIGGER: &str = "Video/recording/recording_trigger";
pub const CAMERA_1: &str = "Video/Camera_1";
pub const CAMERA_3: &str = "Video/Camera_3";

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
        Self::named(name, name)
    }

    pub fn named(name: &str, new_name: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(new_name);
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

    /// Changes bytes of the file itself.
    pub fn patch(self, change: impl FnOnce(&mut Vec<u8>)) -> Self {
        let mut bytes = std::fs::read(&self.path).unwrap();
        change(&mut bytes);
        std::fs::write(&self.path, bytes).unwrap();
        self
    }

    pub fn open(&self) -> Recording {
        Recording::open(&self.path).unwrap()
    }

    pub fn problems(&self) -> Vec<String> {
        let recording = self.open();
        recording
            .findings()
            .iter()
            .map(ToString::to_string)
            .collect()
    }
}

pub trait Edit {
    fn at(&self, path: &str) -> H5Group;
    fn text(&self, name: &str, value: &str);
    fn number(&self, name: &str, value: i64);
    fn boolean(&self, name: &str, value: bool);
    /// Writes a column in the place of another one.
    fn column<T: H5Type>(&self, name: &str, values: &[T]);
    /// The numbers of the images and where they come from.
    fn frame_ids(&self, values: &[u64], source: &str);
    fn texts(&self, name: &str, values: &[&str]);
    fn session_file(&self, text: &str);
    fn dictionary(&self, name: &str, codes: &[u32], entries: &[&str]);
    fn images(&self, layout: &Images) -> H5Dataset;
}

/// How `images` stores its samples.
#[derive(Clone)]
pub struct Images {
    pub shape: [u64; 3],
    pub chunk: [u64; 3],
    pub filters: Vec<(u16, Vec<u32>)>,
    pub sample_bytes: u32,
}

impl Images {
    /// As the recorder writes them, but not compressed, which the library
    /// cannot do here.
    pub fn new(shape: [u64; 3], chunk: [u64; 3], sample_bytes: u32) -> Self {
        let filters = [
            (FILTER_SHUFFLE, vec![sample_bytes]),
            (FILTER_FLETCHER32, vec![]),
        ];
        Self {
            shape,
            chunk,
            filters: filters.into(),
            sample_bytes,
        }
    }
}

fn stored_text(value: &str) -> (DatatypeMessage, Vec<u8>) {
    let mut bytes = value.as_bytes().to_vec();
    bytes.resize(value.len().max(1), 0);
    let datatype = DatatypeMessage::FixedString {
        size: bytes.len() as u32,
        padding: 1,
        charset: 1,
    };
    (datatype, bytes)
}

impl Edit for H5Group {
    fn at(&self, path: &str) -> H5Group {
        self.group(path).unwrap()
    }

    fn text(&self, name: &str, value: &str) {
        let (datatype, bytes) = stored_text(value);
        self.set_attr_typed(name, datatype, bytes).unwrap();
    }

    fn frame_ids(&self, values: &[u64], source: &str) {
        self.column("frame_id", values);
        let (datatype, bytes) = stored_text(source);
        let column = self.dataset_writer("frame_id").unwrap();
        column.set_attr_typed("source", datatype, bytes).unwrap();
    }

    fn number(&self, name: &str, value: i64) {
        self.set_attr_numeric(name, &value).unwrap();
    }

    fn boolean(&self, name: &str, value: bool) {
        self.set_attr_numeric(name, &HBool::from(value)).unwrap();
    }

    fn column<T: H5Type>(&self, name: &str, values: &[T]) {
        let _ = self.delete_link(name);
        let column = self.new_dataset::<T>().shape([values.len() as u64]);
        column.create(name).unwrap().write_raw(values).unwrap();
    }

    fn session_file(&self, text: &str) {
        let name = "effective-session.toml";
        self.delete_link(name).unwrap();
        let datatype = DatatypeMessage::FixedString {
            size: text.len() as u32,
            padding: 1,
            charset: 1,
        };
        let file = self.new_dataset::<u8>().datatype(datatype);
        let file = file.scalar().create(name).unwrap();
        file.write_raw_bytes(text.as_bytes()).unwrap();
    }

    fn texts(&self, name: &str, values: &[&str]) {
        let _ = self.delete_link(name);
        let size = values
            .iter()
            .map(|value| value.len())
            .max()
            .unwrap_or(1)
            .max(1);
        let mut bytes = Vec::new();
        for value in values {
            bytes.extend(value.as_bytes());
            bytes.resize(bytes.len().next_multiple_of(size), 0);
        }
        let datatype = DatatypeMessage::FixedString {
            size: size as u32,
            padding: 1,
            charset: 1,
        };
        let column = self.new_dataset::<u8>().datatype(datatype);
        let column = column.shape([values.len() as u64]).create(name).unwrap();
        column.write_raw_bytes(&bytes).unwrap();
    }

    fn dictionary(&self, name: &str, codes: &[u32], entries: &[&str]) {
        let mut packed = Vec::new();
        for entry in entries {
            packed.extend((entry.len() as u32).to_le_bytes());
            packed.extend(entry.as_bytes());
        }
        self.column(name, codes);
        self.column(&format!("{name}_dictionary"), &packed);
    }

    fn images(&self, layout: &Images) -> H5Dataset {
        let _ = self.delete_link("images");
        let filters = layout.filters.iter().map(|(id, parameters)| Filter {
            id: *id,
            flags: 0,
            cd_values: parameters.clone(),
            name: None,
        });
        let images = self
            .new_dataset::<u8>()
            .datatype(DatatypeMessage::FixedPoint {
                size: layout.sample_bytes,
                byte_order: ByteOrder::LittleEndian,
                signed: false,
                bit_offset: 0,
                bit_precision: 8 * layout.sample_bytes as u16,
                lsb_pad: BitPad::Zero,
                msb_pad: BitPad::Zero,
            });
        let images = images.shape(layout.shape).chunk(&layout.chunk);
        let filters = FilterPipeline {
            filters: filters.collect(),
        };
        images.filter_pipeline(filters).create("images").unwrap()
    }
}
