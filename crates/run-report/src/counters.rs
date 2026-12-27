//! The transport counters that count faults, and every line that tells their
//! values.

use crate::history::{MAX_CAMERAS, MAX_ID_BYTES};
use cam_recorder_events::{
    EventBody, FaultEvidence, HostNanos, IntegrityCounters, TransportCounters, TransportFault,
};
use std::collections::{BTreeMap, BTreeSet};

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

/// The cameras that every line names that has to name all of them.
#[derive(Debug, Default)]
pub(crate) struct Named {
    cameras: Option<BTreeSet<String>>,
    has_reading: bool,
}

impl Named {
    /// The recorder makes the first reading before it starts the cameras.
    pub(crate) fn add_reading(&mut self, reading: &IntegrityCounters) {
        self.has_reading = true;
        self.add(reading.unavailable.keys());
    }

    pub(crate) fn add(&mut self, cameras: impl Iterator<Item = impl AsRef<str>>) {
        let cameras = cameras.filter(|camera| camera.as_ref().len() <= MAX_ID_BYTES);
        let cameras = cameras.take(MAX_CAMERAS);
        let cameras: BTreeSet<_> = cameras.map(|camera| camera.as_ref().to_owned()).collect();
        match &mut self.cameras {
            Some(named) => named.retain(|camera| cameras.contains(camera)),
            None => self.cameras = Some(cameras),
        }
    }

    /// Why nobody can know that no counter rose while the `cameras` were open.
    pub(crate) fn problem(&self, cameras: &BTreeSet<String>) -> Option<String> {
        let Some(named) = self.cameras.as_ref().filter(|_| self.has_reading) else {
            return Some(
                "The log has no reading of the transport counters, so a fault of them can be \
                 missing"
                    .into(),
            );
        };
        let mut left_out = cameras.iter().filter(|camera| !named.contains(*camera));
        left_out.next().map(|camera| {
            format!(
                "Not every line about the transport counters or the number of frames has all \
                 values of camera {camera}, so a fault of it can be missing"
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

    pub(crate) fn of(self, values: &TransportCounters) -> Option<u64> {
        FAULT_COUNTERS[self.0].1(values)
    }

    /// It tells of the last moments only and can fall again.
    fn can_fall(self) -> bool {
        matches!(
            self.name(),
            "period_limit_violations" | "missing_camera_response_count"
        )
    }

    /// Whether a fault says by how much it rose. The recorder calculates with 16
    /// bits.
    fn is_increment(self, told: u64, before: u64, after: u64) -> bool {
        if self.can_fall() {
            return told == after.saturating_sub(before);
        }
        after.checked_sub(before) == Some(told)
            || u64::from((after as u16).wrapping_sub(before as u16)) == told
    }
}

/// The counter whose increment in a fault is another one than its values show.
pub(crate) fn wrong_increment(fault: &TransportFault) -> Option<&'static str> {
    let is_wrong = |counter: &Counter| {
        let values = counter.of(&fault.before).zip(counter.of(&fault.after));
        let told = fault.increments.get(counter.name()).copied().unwrap_or(0);
        values.is_some_and(|(before, after)| !counter.is_increment(told, before, after))
    };
    Counter::all().find(is_wrong).map(Counter::name)
}

/// When the recorder read a value that a line tells.
///
/// It can be as old as the last reading before the moment that the value is
/// about, because the recorder makes at most one in a second.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Moment {
    pub(crate) time: Option<HostNanos>,
    /// That reading.
    pub(crate) reading: Option<HostNanos>,
    /// The recorder read it before this.
    pub(crate) latest: Option<HostNanos>,
}

/// Values of cameras in a line.
pub(crate) struct Told<'a> {
    pub(crate) cameras: Vec<(&'a String, &'a TransportCounters)>,
    /// By how much the counters rose since the values before, as a fault tells.
    pub(crate) increments: Option<&'a BTreeMap<String, u64>>,
    /// The recorder read them at some time after the recording that the line is
    /// about.
    pub(crate) is_after: bool,
}

impl Told<'_> {
    /// The cameras without a counter that has no value although it should.
    pub(crate) fn whole_cameras(&self) -> impl Iterator<Item = &String> {
        let whole = self.cameras.iter().filter(|(_, values)| {
            let reasons = Some(&values.unavailable_reasons);
            let mut all = Counter::all();
            all.all(|one| one.of(values).is_some() || is_excused(one.name(), reasons))
        });
        whole.map(|(camera, _)| *camera)
    }
}

/// All values that an event tells, the oldest first.
pub(crate) fn told_by(body: &EventBody) -> Vec<Told<'_>> {
    let of = |cameras, increments| Told {
        cameras,
        increments,
        is_after: false,
    };
    let (first, second) = match body {
        EventBody::PublicationContinuity(event) => (
            &event.handoff.transport_counters_before,
            &event.transport_counters_after,
        ),
        EventBody::PublicationDrained(event) => (&event.handoff.transport_counters_before, &None),
        EventBody::AcquisitionStopped(event) => (&event.transport_counters, &None),
        EventBody::IntegrityFault(event) => {
            let FaultEvidence::Transport(fault) = &event.fault.evidence else {
                return Vec::new();
            };
            let camera = &fault.camera_id;
            return vec![
                of(vec![(camera, &fault.before)], None),
                of(vec![(camera, &fault.after)], Some(&fault.increments)),
            ];
        }
        _ => return Vec::new(),
    };
    let first = first.iter().map(|all| of(all.iter().collect(), None));
    let second = second.iter().map(|all| Told {
        is_after: true,
        ..of(all.iter().collect(), None)
    });
    first.chain(second).collect()
}

/// What the lines so far tell about one counter of one camera in an acquisition.
#[derive(Debug, Default)]
pub(crate) struct Level {
    known: Option<Known>,
    /// The last reading that found no fault in it.
    pub(crate) read: Option<HostNanos>,
    /// When it could begin again, and what was known before. A line can still
    /// tell a value from that time.
    restarted: Option<HostNanos>,
    before: Option<Known>,
}

#[derive(Debug)]
struct Known {
    value: u64,
    /// When the recorder read it first.
    since: Moment,
    /// All values were in here.
    lowest: u64,
    highest: u64,
    /// The recorder certainly read this value then or later.
    reading: Option<HostNanos>,
}

impl Level {
    /// Takes the value that a line tells. Nothing is wrong with it if it is the
    /// known one, or an older one that a line tells late. A line without a value
    /// changes nothing.
    ///
    /// Otherwise returns the known value, and the last reading that certainly had
    /// it.
    pub(crate) fn take(
        &mut self,
        counter: Counter,
        found: u64,
        from: Moment,
    ) -> Option<(u64, Option<HostNanos>)> {
        // The last reading can have been one without this counter.
        let reading = from.reading.min(self.read);
        let from = Moment { reading, ..from };
        let level = if from.time < self.restarted {
            &mut self.before
        } else {
            &mut self.known
        };
        let known = level.get_or_insert(Known {
            value: found,
            since: from,
            lowest: found,
            highest: found,
            reading,
        });
        let unexplained = (known.value, known.reading.min(reading));
        let was_known = (known.lowest..=known.highest).contains(&found);
        let is_older = from.latest < known.since.reading
            || !counter.can_fall() && was_known && reading < known.since.time;
        let is_known = found == known.value
            || if is_older {
                found >= known.lowest && (found <= known.highest || counter.can_fall())
            } else {
                found < known.value && counter.can_fall()
            };
        known.lowest = known.lowest.min(found);
        known.highest = known.highest.max(found);
        if found == known.value {
            known.reading = known.reading.max(reading);
        } else if !is_older {
            (known.value, known.since, known.reading) = (found, from, reading);
        }
        (!is_known).then_some(unexplained)
    }

    /// Notes that the counter can begin again at this time.
    pub(crate) fn restart(&mut self, time: HostNanos) {
        self.restarted = self.restarted.max(Some(time));
        if let Some(mut known) = self.known.take() {
            // It can begin again several times.
            if let Some(before) = &self.before {
                known.lowest = known.lowest.min(before.lowest);
                known.highest = known.highest.max(before.highest);
            }
            self.before = Some(known);
        }
    }
}

/// Whether a counter need not have a value. The recorder does not take these two
/// from a camera that follows another one, and gives a reason.
pub(crate) fn is_excused(name: &str, reasons: Option<&BTreeMap<String, String>>) -> bool {
    let of_generator = [
        "frame_trigger_missed_count",
        "missing_camera_response_count",
    ];
    of_generator.contains(&name) && reasons.is_some_and(|all| all.contains_key(name))
}

/// The counters of each camera that a reading has a value for.
pub(crate) fn read(event: &IntegrityCounters) -> impl Iterator<Item = (&str, Counter)> {
    let cameras = event.unavailable.iter().filter(|_| event.error.is_none());
    cameras.flat_map(|(camera, missing)| {
        let reasons = event.unavailable_reasons.get(camera).into_iter().flatten();
        let missing = missing.iter().chain(reasons.map(|(name, _)| name));
        let missing: BTreeSet<_> = missing.map(String::as_str).collect();
        // A name that is no counter can stand for any of them.
        let counts_no_fault = ["trigger_input_count", "camera_trigger_output_count"];
        let are_known = missing
            .iter()
            .all(|name| counts_no_fault.contains(name) || Counter::named(name).is_some());
        Counter::all()
            .filter(move |counter| are_known && !missing.contains(counter.name()))
            .map(move |counter| (camera.as_str(), counter))
    })
}
