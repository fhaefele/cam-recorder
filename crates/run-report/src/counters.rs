//! The transport counters that count faults.

use crate::{
    faults::Camera,
    history::{MAX_CAMERAS, MAX_ID_BYTES},
};
use cam_recorder_events::{
    EventBody, IntegrityCounters, PerCamera, PublicationContinuity, Record, TransportCounters,
    TransportFault,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
};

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

/// Which cameras the readings of a session are about. The recorder makes the
/// first one before it starts the cameras, and names all of them in each.
#[derive(Debug, Default)]
pub(crate) struct Readings {
    /// The cameras that every reading names.
    named: Option<BTreeSet<String>>,
}

impl Readings {
    pub(crate) fn add(&mut self, reading: &IntegrityCounters) {
        let cameras = &reading.unavailable;
        match &mut self.named {
            Some(named) => named.retain(|camera| cameras.contains_key(camera)),
            None => {
                let possible = cameras.keys().filter(|camera| camera.len() <= MAX_ID_BYTES);
                self.named = Some(possible.take(MAX_CAMERAS).cloned().collect());
            }
        }
    }

    /// Why nobody can know that no counter rose while the `cameras` were open.
    pub(crate) fn problem(&self, cameras: &BTreeSet<&str>) -> Option<String> {
        let Some(named) = &self.named else {
            return Some(
                "The log has no reading of the transport counters, so a fault of them can be \
                 missing"
                    .into(),
            );
        };
        if named.is_empty() && cameras.is_empty() {
            return Some(
                "The readings of the transport counters name no camera, so a fault can be missing"
                    .into(),
            );
        }
        let mut left_out = cameras.iter().filter(|camera| !named.contains(**camera));
        left_out.next().map(|camera| {
            format!(
                "Not every reading of the transport counters names camera {camera}, so a fault \
                 of it can be missing"
            )
        })
    }
}

/// A counter by its place in [`FAULT_COUNTERS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Counter(usize);

impl Counter {
    pub(crate) fn all() -> impl Iterator<Item = Self> {
        (0..FAULT_COUNTERS.len()).map(Self)
    }

    pub(crate) fn named(name: &str) -> Option<Self> {
        Self::all().find(|counter| counter.name() == name)
    }

    pub(crate) fn name(self) -> &'static str {
        FAULT_COUNTERS[self.0].0
    }

    fn of(self, values: &TransportCounters) -> Option<u64> {
        FAULT_COUNTERS[self.0].1(values)
    }

    /// Whether a reading can name it, also if it counts no faults.
    fn is_known(name: &str) -> bool {
        matches!(name, "trigger_input_count" | "camera_trigger_output_count")
            || Self::named(name).is_some()
    }

    /// It tells of the last moments only and can fall again.
    fn can_fall(self) -> bool {
        matches!(
            self.name(),
            "period_limit_violations" | "missing_camera_response_count"
        )
    }

    /// By how much a fault says that it rose. The counters have 32 bits.
    fn increment(self, before: u64, after: u64) -> u64 {
        if self.can_fall() {
            after.saturating_sub(before)
        } else {
            u64::from((after as u32).wrapping_sub(before as u32))
        }
    }
}

/// The lowest and the highest value of each counter in an acquisition, as far as
/// faults explain the difference.
///
/// Lines about recordings wait in a queue and can come after newer ones, so an
/// older value again says nothing new.
#[derive(Debug, Default)]
pub(crate) struct Levels(BTreeMap<(Camera, Counter), (u64, u64)>);

/// A counter that has another value than the lines before it tell.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Unexplained {
    pub(crate) counter: Counter,
    pub(crate) known: u64,
    pub(crate) found: u64,
}

impl Levels {
    pub(crate) fn take(&mut self, camera: Camera, values: &TransportCounters) -> Vec<Unexplained> {
        let mut unexplained = Vec::new();
        for counter in Counter::all() {
            let Some(found) = counter.of(values) else {
                continue;
            };
            let (lowest, highest) = self.0.entry((camera, counter)).or_insert((found, found));
            let known = if found > *highest {
                *highest
            } else if found < *lowest && !counter.can_fall() {
                *lowest
            } else {
                found
            };
            if known != found {
                unexplained.push(Unexplained {
                    counter,
                    known,
                    found,
                });
            }
            (*lowest, *highest) = (found.min(*lowest), found.max(*highest));
        }
        unexplained
    }

    /// Takes the values that a line gives as the reason of a fault.
    pub(crate) fn explain(&mut self, camera: Camera, values: &TransportCounters) {
        self.take(camera, values);
    }
}

/// The counter whose increment in a fault is another one than its values show.
pub(crate) fn wrong_increment(fault: &TransportFault) -> Option<&'static str> {
    let is_wrong = |counter: &Counter| {
        let values = counter.of(&fault.before).zip(counter.of(&fault.after));
        let told = fault.increments.get(counter.name()).copied().unwrap_or(0);
        values.is_some_and(|(before, after)| counter.increment(before, after) != told)
    };
    Counter::all().find(is_wrong).map(Counter::name)
}

/// Values of the counters in an event about something else.
pub(crate) struct Values<'a> {
    pub(crate) acquisition: NonZeroU64,
    pub(crate) cameras: &'a PerCamera<TransportCounters>,
    /// [`changes`] already compares them with others in the same event.
    pub(crate) are_compared: bool,
}

pub(crate) fn values<'a>(record: &Record, body: &'a EventBody) -> Vec<Values<'a>> {
    let now = record.acquisition_index;
    let values = |acquisition, cameras: &'a Option<_>, are_compared| {
        let cameras = cameras.as_ref()?;
        Some(Values {
            acquisition,
            cameras,
            are_compared,
        })
    };
    let (first, second) = match body {
        EventBody::PublicationContinuity(event) => {
            let captured_in = event.segment.capture_acquisition_index;
            let before = &event.handoff.transport_counters_before;
            let after = values(now, &event.transport_counters_after, before.is_some());
            (
                values(captured_in, before, false),
                // Otherwise they can still be from before the cameras were
                // started again.
                after.filter(|_| captured_in == now),
            )
        }
        EventBody::PublicationDrained(event) => {
            let captured_in = event.segment.capture_acquisition_index;
            let before = &event.handoff.transport_counters_before;
            (values(captured_in, before, false), None)
        }
        EventBody::AcquisitionStopped(event) => {
            (values(now, &event.transport_counters, false), None)
        }
        _ => (None, None),
    };
    first.into_iter().chain(second).collect()
}

/// The counters of each camera that a reading has a value for.
pub(crate) fn read(event: &IntegrityCounters) -> impl Iterator<Item = (&str, Counter)> {
    let cameras = event.unavailable.iter().filter(|_| event.error.is_none());
    cameras.flat_map(|(camera, missing)| {
        let reasons = event.unavailable_reasons.get(camera);
        let is_missing = move |name: &str| {
            missing.iter().any(|one| one == name)
                || reasons.is_some_and(|reasons| reasons.contains_key(name))
        };
        // A name that is no counter can stand for any of them.
        let are_known = missing.iter().all(|name| Counter::is_known(name));
        Counter::all()
            .filter(move |counter| are_known && !is_missing(counter.name()))
            .map(move |counter| (camera.as_str(), counter))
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
