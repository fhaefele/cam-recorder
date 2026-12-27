//! What a browser asks and gets, without the network in between.

use cam_recorder_playback::{Collection, Directory, Player, Sources};
use cam_recorder_web::{Method, Query, Request, Response};
use serde_json::Value;
use std::{
    io::Cursor,
    path::{Path, PathBuf},
};

pub struct Browser {
    pub player: Player,
}

/// One position as the page gets it.
pub struct Shown {
    pub header: Value,
    files: Vec<Vec<u8>>,
}

/// A decoded file.
#[derive(Debug, PartialEq)]
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub samples: Vec<u16>,
}

impl Browser {
    pub fn open(sources: Sources) -> Result<Self, String> {
        let player = Player::new(Collection::open(sources)?);
        Ok(Self { player })
    }

    pub fn of_files(files: &[&Path]) -> Self {
        let files = files.iter().map(PathBuf::from).collect();
        let sources = Sources {
            files,
            ..Sources::default()
        };
        Self::open(sources).unwrap()
    }

    pub fn watching(directory: &Path) -> Self {
        let directory = Some(Directory {
            path: directory.into(),
            recursive: false,
        });
        let sources = Sources {
            files: Vec::new(),
            directory,
            watch: true,
        };
        Self::open(sources).unwrap()
    }

    pub fn send(&self, method: Method, path: &str, fields: &[(&str, &str)]) -> Response {
        let query: Query = fields.iter().copied().collect();
        let request = Request {
            method,
            path: path.into(),
            query,
            body: Vec::new(),
        };
        self.player.answer(&request).unwrap()
    }

    /// The answer as JSON, or the error text.
    pub fn json(
        &self,
        method: Method,
        path: &str,
        fields: &[(&str, &str)],
    ) -> Result<Value, String> {
        let response = self.send(method, path, fields);
        let body: Value = serde_json::from_slice(&response.body()).unwrap();
        match response.status() {
            200 => Ok(body),
            _ => Err(body["error"].as_str().unwrap().into()),
        }
    }

    pub fn list(&self) -> Value {
        self.json(Method::Get, "/api/collection", &[]).unwrap()
    }

    /// The entries as name and state.
    pub fn names(&self) -> Vec<(String, String)> {
        let list = self.list();
        let text = |value: &Value| value.as_str().unwrap().to_owned();
        let entries = list["entries"].as_array().unwrap().iter();
        entries
            .map(|entry| (name_of(entry), text(&entry["state"])))
            .collect()
    }

    /// The IDs of all entries with this name.
    pub fn ids(&self, name: &str) -> Vec<String> {
        let list = self.list();
        let entries = list["entries"].as_array().unwrap().iter();
        let named = entries.filter(|entry| name_of(entry) == name);
        named
            .map(|entry| entry["id"].as_str().unwrap().into())
            .collect()
    }

    pub fn recording(&self) -> Value {
        self.json(Method::Get, "/api/recording", &[]).unwrap()
    }

    pub fn select(&self, id: &str) -> Result<Value, String> {
        self.json(Method::Post, "/api/selection", &[("id", id)])
    }

    pub fn frame(&self, id: &str, position: u64, order: &str) -> Result<Shown, String> {
        self.frame_with(id, position, order, &[])
    }

    pub fn frame_with(
        &self,
        id: &str,
        position: u64,
        order: &str,
        others: &[(&str, &str)],
    ) -> Result<Shown, String> {
        let (list, position) = (self.list(), position.to_string());
        let mut fields = vec![
            ("collection_id", list["collection_id"].as_str().unwrap()),
            ("recording_id", id),
            ("position", &position),
            ("alignment", order),
        ];
        fields.extend(others);
        let response = self.send(Method::Get, "/api/frame", &fields);
        let body = response.body();
        if response.status() != 200 {
            let body: Value = serde_json::from_slice(&body).unwrap();
            return Err(body["error"].as_str().unwrap().into());
        }
        let (length, rest) = body.split_first_chunk().unwrap();
        let (header, mut rest) = rest.split_at(u32::from_be_bytes(*length) as usize);
        let header: Value = serde_json::from_slice(header).unwrap();
        let mut files = Vec::new();
        for length in header["parts"].as_array().unwrap() {
            let (file, others) = rest.split_at(length.as_u64().unwrap() as usize);
            files.push(file.to_vec());
            rest = others;
        }
        assert!(rest.is_empty());
        Ok(Shown { header, files })
    }
}

impl Shown {
    /// The image of a camera, or the word for its absence.
    pub fn picture(&self, camera: usize) -> Result<Picture, String> {
        let camera = &self.header["cameras"][camera];
        let state = camera["state"].as_str().unwrap();
        assert_eq!(state == "image", camera["image"].is_u64());
        match camera["image"].as_u64() {
            Some(part) => Ok(decode(&self.files[part as usize])),
            None => Err(state.into()),
        }
    }
}

/// The label can have more than the name of the file.
fn name_of(entry: &Value) -> String {
    let path = Path::new(entry["path"].as_str().unwrap());
    path.file_name().unwrap().to_str().unwrap().into()
}

/// Samples as in the file. Those of 16 bits are left-aligned.
fn decode(file: &[u8]) -> Picture {
    let mut reader = png::Decoder::new(Cursor::new(file)).read_info().unwrap();
    let mut data = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut data).unwrap();
    assert_eq!(info.color_type, png::ColorType::Grayscale);
    let samples = match info.bit_depth {
        png::BitDepth::Sixteen => {
            let pairs = data.as_chunks().0.iter();
            pairs.map(|&pair| u16::from_be_bytes(pair)).collect()
        }
        _ => data.iter().map(|&sample| sample.into()).collect(),
    };
    Picture {
        width: info.width as usize,
        height: info.height as usize,
        samples,
    }
}
