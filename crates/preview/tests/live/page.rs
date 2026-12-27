//! A client of the Live HTTP service, shared with the recorder command tests.

use serde_json::Value;
use std::{
    io::{Read, Write},
    net::TcpStream,
    time::{Duration, Instant},
};

pub const PATIENCE: Duration = Duration::from_secs(20);

pub struct Answer {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Answer {
    fn parse(bytes: &[u8]) -> Self {
        let end = bytes.windows(4).position(|four| four == b"\r\n\r\n");
        let end = end.expect("a whole answer");
        let head = String::from_utf8(bytes[..end].to_vec()).unwrap();
        Self {
            status: head.split(' ').nth(1).unwrap().parse().unwrap(),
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
        let generation = self.state["generation"].as_str().unwrap_or("1");
        let target = format!(
            "/api/live?client={client}&session={session}&generation={generation}&seen={seen}&version={version}{wish}"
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
