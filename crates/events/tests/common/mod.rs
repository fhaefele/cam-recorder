#![allow(dead_code, unused_imports)]

mod recorder;
mod verdict;

use cam_recorder_events::{Event, LogReader, Record, StatusStream};
use std::{
    fs::File,
    io::{self, PipeReader, Read},
    thread::{self, JoinHandle},
};

pub use recorder::{Accepted, RUN, Recorder, log_with, text};
pub use verdict::{judge, judge_log, read};

/// A stream, and what its reader gets.
pub fn pipe() -> (PipeReader, StatusStream) {
    let (reader, writer) = io::pipe().unwrap();
    #[cfg(unix)]
    let writer = std::os::fd::OwnedFd::from(writer);
    #[cfg(windows)]
    let writer = std::os::windows::io::OwnedHandle::from(writer);
    (reader, StatusStream::new(File::from(writer)))
}

/// A stream that is read at once, and all of its text when it has ended.
///
/// A stream only waits a moment for its end. A file on a slow disk could still
/// be written then, while the test already reads it.
pub fn read_stream() -> (JoinHandle<String>, StatusStream) {
    let (mut reader, stream) = pipe();
    let text = thread::spawn(move || {
        let mut text = String::new();
        reader.read_to_string(&mut text).unwrap();
        text
    });
    (text, stream)
}

/// A synthetic example of the explicit restart added after this legacy session.
pub const RESTART: &str = concat!(
    r#"{"event":"tuning-restarting","event_version":2,"monotonic_ns":20,"acquisition_index":1,"#,
    r#""configuration_revision":0,"next_acquisition_index":2,"acknowledgement_output":"low","#,
    r#""frame_triggers_stopped":true,"outstanding_segments":0}"#,
);

/// A legacy session. It was not written by this crate.
pub const SESSION: &str = include_str!("../session.jsonl");

pub fn records(log: &str) -> Vec<Record> {
    LogReader::new(log.as_bytes())
        .map(|entry| entry.content.expect("a readable line"))
        .collect()
}

pub fn events(log: &str) -> Vec<Event> {
    records(log)
        .into_iter()
        .map(|record| {
            let shown = format!("{record:?}");
            record.into_event().expect(&shown)
        })
        .collect()
}

/// The first event of that name in the example session.
pub fn event(name: &str) -> Event {
    events(SESSION)
        .into_iter()
        .find(|event| event.body.name() == name)
        .expect("the example session has every event")
}
