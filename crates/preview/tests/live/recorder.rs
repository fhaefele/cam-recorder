//! A recorder with simulated cameras, and pages without a browser.

use crate::simulation::{Cameras, settings};
use cam_recorder_events::Capacity;
use cam_recorder_model::{CameraName, PixelFormat};
use cam_recorder_preview::{Feed, Preview, Reporter, Started, Status};
use serde_json::Value;
use std::{
    io::{Read, Write},
    net::TcpStream,
    num::NonZeroU64,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub const PATIENCE: Duration = Duration::from_secs(20);

type Sample = Arc<dyn Fn(u64, CameraName, usize, usize) -> u16 + Send + Sync>;

/// Offers images at 200 Hz on a thread of its own.
pub struct Recorder {
    pub preview: Preview,
    pub reporter: Reporter,
    pub feed: Arc<Mutex<Feed>>,
    pub port: u16,
    is_over: Arc<AtomicBool>,
    is_stalled: Arc<AtomicBool>,
    offered: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl Recorder {
    /// `sample` gives the samples of a group, camera, column and row. There are
    /// ten groups, which are offered again and again.
    pub fn start(
        cameras: &[(u8, u64, u64, u16)],
        format: PixelFormat,
        preview: &str,
        sample: impl Fn(u64, CameraName, usize, usize) -> u16 + Send + Sync + 'static,
    ) -> Self {
        let sample: Sample = Arc::new(sample);
        let settings = settings(cameras, format, 200, preview);
        let source = Cameras::new(&settings, 10);
        let groups: Vec<_> = (0..10)
            .map(|group| {
                source
                    .group(|camera, x, y| sample(group, camera, x, y))
                    .unwrap()
            })
            .collect();
        let started = Preview::start(&settings, "/runs/run-7".as_ref());
        let Started {
            preview,
            feed,
            reporter,
        } = started.unwrap_or_else(|failure| panic!("{}", failure.message));
        let port = preview.url().trim_end_matches('/').rsplit(':').next();
        let port = port.unwrap().parse().unwrap();
        let feed = Arc::new(Mutex::new(feed));
        let (is_over, is_stalled) = (Arc::<AtomicBool>::default(), Arc::<AtomicBool>::default());
        let offered = Arc::<AtomicU64>::default();
        let thread = thread::spawn({
            let (feed, is_over) = (Arc::clone(&feed), Arc::clone(&is_over));
            let (is_stalled, offered) = (Arc::clone(&is_stalled), Arc::clone(&offered));
            move || {
                while !is_over.load(Ordering::Relaxed) {
                    if !is_stalled.load(Ordering::Relaxed) {
                        let number = offered.fetch_add(1, Ordering::Relaxed);
                        feed.lock().unwrap().offer(&groups[number as usize % 10]);
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            }
        });
        Self {
            preview,
            reporter,
            feed,
            port,
            is_over,
            is_stalled,
            offered,
            thread: Some(thread),
        }
    }

    pub fn stall(&self, is_stalled: bool) {
        self.is_stalled.store(is_stalled, Ordering::Relaxed);
    }

    pub fn offered(&self) -> u64 {
        self.offered.load(Ordering::Relaxed)
    }

    pub fn state(&self) -> Value {
        get(self.port, "/api/state").json()
    }

    /// The preview, after the cameras were stopped.
    pub fn finish(mut self) -> Preview {
        self.is_over.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
        self.preview
    }
}

pub fn status(state: &'static str) -> Status {
    Status {
        state,
        publishing: 1,
        capacity: Capacity {
            recording_capacity: NonZeroU64::new(3).unwrap(),
            outstanding_segments: 2,
        },
        last_decline: None,
        warnings: Vec::new(),
    }
}

pub struct Answer {
    pub status: u16,
    pub head: String,
    pub body: Vec<u8>,
}

impl Answer {
    fn parse(bytes: &[u8]) -> Self {
        let end = bytes.windows(4).position(|four| four == b"\r\n\r\n");
        let end = end.expect("a whole answer");
        let head = String::from_utf8(bytes[..end].to_vec()).unwrap();
        Self {
            status: head.split(' ').nth(1).unwrap().parse().unwrap(),
            head,
            body: bytes[end + 4..].to_vec(),
        }
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }

    /// The header of a packet and its images.
    pub fn packet(&self) -> (Value, Vec<Vec<u8>>) {
        assert_eq!(self.status, 200, "{}", String::from_utf8_lossy(&self.body));
        let (length, rest) = self.body.split_first_chunk::<4>().unwrap();
        let (header, mut files) = rest.split_at(u32::from_be_bytes(*length) as usize);
        let header: Value = serde_json::from_slice(header).unwrap();
        let lengths = header["parts"].as_array().unwrap().iter();
        let parts = lengths.map(|length| {
            let (part, rest) = files.split_at(length.as_u64().unwrap() as usize);
            files = rest;
            part.to_vec()
        });
        let parts = parts.collect();
        (header, parts)
    }
}

/// Sends a request without reading the answer.
pub fn send(port: u16, method: &str, target: &str, headers: &str) -> TcpStream {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    let request = format!("{method} {target} HTTP/1.1\r\n{headers}\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    stream
}

pub fn read(mut stream: TcpStream) -> Answer {
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).unwrap();
    Answer::parse(&bytes)
}

pub fn get(port: u16, target: &str) -> Answer {
    read(send(
        port,
        "GET",
        target,
        &format!("Host: localhost:{port}\r\n"),
    ))
}

pub fn post(port: u16, target: &str) -> Answer {
    read(send(
        port,
        "POST",
        target,
        &format!("Host: localhost:{port}\r\n"),
    ))
}

/// What a page keeps between its requests.
pub struct Page {
    port: u16,
    client: String,
    session: String,
    seen: u64,
    version: u64,
    /// More fields of its requests, each with a leading `&`.
    pub wish: String,
    pub state: Value,
}

impl Page {
    pub fn new(port: u16, client: &str) -> Self {
        Self {
            port,
            client: client.into(),
            session: String::new(),
            seen: 0,
            version: 0,
            wish: String::new(),
            state: Value::Null,
        }
    }

    pub fn send(&self) -> TcpStream {
        let Self {
            port,
            client,
            session,
            seen,
            version,
            wish,
            ..
        } = self;
        let target = format!(
            "/api/live?client={client}&session={session}&seen={seen}&version={version}{wish}"
        );
        send(
            *port,
            "GET",
            &target,
            &format!("Host: localhost:{port}\r\n"),
        )
    }

    pub fn take(&mut self, answer: &Answer) -> (Value, Vec<Vec<u8>>) {
        let (header, parts) = answer.packet();
        self.session = header["session"].as_str().unwrap().into();
        self.seen = header["number"].as_u64().unwrap_or(self.seen);
        if let Some(state) = header.get("state") {
            self.version = state["version"].as_u64().unwrap();
            self.state = state.clone();
        }
        (header, parts)
    }

    pub fn ask(&mut self) -> (Value, Vec<Vec<u8>>) {
        let answer = read(self.send());
        self.take(&answer)
    }

    /// Asks until there are images.
    pub fn images(&mut self) -> (Value, Vec<Vec<u8>>) {
        let end = Instant::now() + PATIENCE;
        loop {
            let (header, parts) = self.ask();
            if !parts.is_empty() {
                return (header, parts);
            }
            assert!(Instant::now() < end, "no images: {header}");
        }
    }
}
