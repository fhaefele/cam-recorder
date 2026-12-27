#![allow(dead_code, unused_imports)]

mod recorder;
mod verdict;

use cam_recorder_events::{Event, LogReader, Record};
pub use recorder::{Accepted, RUN, Recorder, log_with, text};
pub use verdict::{judge, judge_log, read};

/// A session with every kind of event. It was not written by this crate.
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
