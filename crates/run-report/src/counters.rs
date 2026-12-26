//! The transport counters that count faults.

use cam_recorder_events::{IntegrityCounters, PerCamera, PublicationContinuity, TransportCounters};
use std::collections::BTreeSet;

type Read = fn(&TransportCounters) -> Option<u64>;

/// The recorder reports a fault if one of them rises.
pub(crate) const FAULT_COUNTERS: [(&str, Read); 7] = [
    ("overflow_count", |all| all.overflow_count),
    ("camera_frame_lost_count", |all| all.camera_frame_lost_count),
    ("camera_frame_corrupt_count", |all| {
        all.camera_frame_corrupt_count
    }),
    ("trigger_ack_missing_count", |all| {
        all.trigger_ack_missing_count
    }),
    ("period_limit_violations", |all| all.period_limit_violations),
    ("frame_trigger_missed_count", |all| {
        all.frame_trigger_missed_count
    }),
    ("missing_camera_response_count", |all| {
        all.missing_camera_response_count
    }),
];

/// The counters of each camera that a reading has a value for.
pub(crate) fn read(event: &IntegrityCounters) -> impl Iterator<Item = (&str, &'static str)> {
    let cameras = event.unavailable.iter().filter(|_| event.error.is_none());
    cameras.flat_map(|(camera, missing)| {
        let is_missing = |name: &str| missing.iter().any(|one| one == name);
        let names = FAULT_COUNTERS.iter().map(|(name, _)| *name);
        names
            .filter(move |name| !is_missing(name))
            .map(move |name| (camera.as_str(), name))
    })
}

/// A counter that was another one after a recording was handed over than before.
#[derive(Debug)]
pub(crate) struct Change<'a> {
    pub(crate) camera: &'a str,
    pub(crate) counter: &'static str,
    pub(crate) before: Option<u64>,
    pub(crate) after: Option<u64>,
}

pub(crate) fn changes(event: &PublicationContinuity) -> Vec<Change<'_>> {
    let (Some(before), Some(after)) = (
        &event.handoff.transport_counters_before,
        &event.transport_counters_after,
    ) else {
        return Vec::new();
    };
    let cameras: BTreeSet<_> = before.keys().chain(after.keys()).collect();
    let compared = cameras.into_iter().flat_map(|camera| {
        FAULT_COUNTERS.iter().map(move |(counter, read)| {
            let value = |all: &PerCamera<TransportCounters>| all.get(camera).and_then(read);
            Change {
                camera,
                counter,
                before: value(before),
                after: value(after),
            }
        })
    });
    compared
        .filter(|change| change.before != change.after)
        .collect()
}
