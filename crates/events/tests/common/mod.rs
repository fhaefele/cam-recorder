#![allow(dead_code)]

use cam_recorder_events::{Decoded, Event, LogReader, Record};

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
        .map(|record| Event {
            monotonic_ns: record.monotonic_ns,
            acquisition_index: record.acquisition_index,
            configuration_revision: record.configuration_revision,
            body: match record.body {
                Decoded::Event(body) => body,
                other => panic!("{}: {other:?}", record.name),
            },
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
