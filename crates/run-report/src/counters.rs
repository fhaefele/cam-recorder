//! The transport counters that count faults, and every line that tells their
//! values.

use crate::history::{MAX_CAMERAS, MAX_ID_BYTES};
use cam_recorder_events::{
    EventBody, FaultEvidence, HostNanos, IntegrityCounters, TransportCounters, TransportFault,
};
use std::collections::{BTreeMap, BTreeSet};

type Read = fn(&TransportCounters) -> Option<u64>;

/// Every fault of the transport shows in one of them.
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

    /// Whether the recorder always reports a fault if it rises. If the board misses an
    /// acknowledgement of a trigger or another answer of the camera, the image can still have
    /// come. Older versions reported that as well.
    pub(crate) fn proves_loss(self) -> bool {
        !matches!(
            self.name(),
            "trigger_ack_missing_count" | "missing_camera_response_count"
        )
    }

    /// It tells of the last moments only and can fall again.
    fn can_fall(self) -> bool {
        matches!(
            self.name(),
            "period_limit_violations" | "missing_camera_response_count"
        )
    }

    /// Older Rust recordings left an overflow out of the numeric increases.
    /// A later successful reading does not undo that evidence.
    fn legacy_overflow(self, fault: &TransportFault) -> bool {
        fault.unknown_increments.is_none()
            && self.proves_loss()
            && self.of(&fault.before).is_some()
            && self.of(&fault.after).is_none()
            && fault
                .after
                .unavailable_reasons
                .get(self.name())
                .is_some_and(|why| why == TransportCounters::OVERFLOWED)
    }

    /// Python and older version 2 recordings can report 16-bit wrapping.
    fn is_increment(self, told: u64, before: u64, after: u64) -> bool {
        if self.can_fall() {
            return told == after.saturating_sub(before);
        }
        after.checked_sub(before) == Some(told)
            || u64::from((after as u16).wrapping_sub(before as u16)) == told
    }

    /// The monitor reports only counters that prove a fault. A smaller
    /// hardware value gives no wrap size. The software counter starts at
    /// zero again, so its new value is a lower bound.
    fn agrees(self, fault: &TransportFault, unknown: bool) -> bool {
        let name = self.name();
        let told = fault.increments.get(name).copied();
        let absent = !unknown && told.is_none();
        if [&fault.before, &fault.after].into_iter().any(|values| {
            self.of(values).is_some() && values.unavailable_reasons.contains_key(name)
        }) {
            return false;
        }
        let Some(before) = self.of(&fault.before).filter(|_| self.proves_loss()) else {
            return absent;
        };
        let Some(after) = self.of(&fault.after) else {
            let why = fault.after.unavailable_reasons.get(name);
            let overflowed = why.is_some_and(|why| why == TransportCounters::OVERFLOWED);
            return told.is_none() && unknown == overflowed;
        };
        if after > before {
            return !unknown && told == Some(after - before);
        }
        if after == before || self.can_fall() {
            return absent;
        }
        if name == "frame_trigger_missed_count" {
            return !unknown && told == (after > 0).then_some(after);
        }
        unknown && told.is_none()
    }
}

pub(crate) fn describe_increases(fault: &TransportFault) -> String {
    let mut description = fault.describe_increments();
    for counter in Counter::all().filter(|counter| counter.legacy_overflow(fault)) {
        if !description.is_empty() {
            description.push_str(", ");
        }
        description.push_str(counter.name());
        description.push_str(" increased by an unknown amount");
    }
    description
}

/// The counter whose reported increase disagrees with its readings.
pub(crate) fn wrong_increment(fault: &TransportFault) -> Option<&'static str> {
    if fault
        .unknown_increments
        .as_ref()
        .is_some_and(BTreeSet::is_empty)
        && fault.increments.is_empty()
    {
        return Some("the transport counters");
    }
    let is_wrong = |counter: &Counter| {
        if let Some(unknown) = &fault.unknown_increments {
            return !counter.agrees(fault, unknown.contains(counter.name()));
        }
        let values = counter.of(&fault.before).zip(counter.of(&fault.after));
        let told = fault.increments.get(counter.name()).copied().unwrap_or(0);
        values.map_or(told > 0, |(before, after)| {
            let is_left_out = told == 0 && !counter.proves_loss();
            !is_left_out && !counter.is_increment(told, before, after)
        })
    };
    Counter::all().find(is_wrong).map(Counter::name)
}

/// Keep the order of the messages separate from what the counter
/// reading proves. Older logs only give the message time.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Reading {
    pub(crate) logged: HostNanos,
    pub(crate) through: HostNanos,
}

/// When the recorder read a value that a line tells.
///
/// It can be as old as the last reading before the moment that the value is
/// about, because the recorder makes at most one in a second.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Moment {
    pub(crate) time: Option<HostNanos>,
    /// That reading.
    pub(crate) reading: Option<Reading>,
    /// The recorder read it before this.
    pub(crate) latest: Option<HostNanos>,
}

/// Values of cameras in a line.
pub(crate) struct Told<'a> {
    pub(crate) cameras: Vec<(&'a String, &'a TransportCounters)>,
    /// Only the second snapshot of a fault describes an increase.
    fault: Option<&'a TransportFault>,
    /// The recorder read them at some time after the recording that the line is
    /// about.
    pub(crate) is_after: bool,
}

impl Told<'_> {
    pub(crate) fn rose(&self, counter: Counter) -> bool {
        self.fault.is_some_and(|fault| {
            let name = counter.name();
            fault.increments.get(name).is_some_and(|count| *count > 0)
                || counter.legacy_overflow(fault)
                || fault
                    .unknown_increments
                    .as_ref()
                    .is_some_and(|unknown| unknown.contains(name))
        })
    }

    /// A reset, wrap or unknown increase cannot date a rise to the
    /// interval between two numeric readings.
    pub(crate) fn increased(&self, counter: Counter) -> bool {
        self.fault.is_some_and(|fault| {
            let values = counter.of(&fault.before).zip(counter.of(&fault.after));
            values.is_some_and(|(before, after)| after > before) && wrong_increment(fault).is_none()
        })
    }

    pub(crate) fn has_unrecognized_counter(&self) -> bool {
        self.fault.is_some_and(|fault| {
            fault
                .increments
                .keys()
                .chain(fault.unknown_increments.iter().flatten())
                .any(|name| Counter::named(name).is_none())
        })
    }

    /// The cameras without a counter that has no value although it should.
    pub(crate) fn whole_cameras(&self) -> impl Iterator<Item = &String> {
        let whole = self.cameras.iter().filter(|(_, values)| {
            let reasons = Some(&values.unavailable_reasons);
            let is_known = |one: Counter| {
                one.of(values).is_some() && !values.unavailable_reasons.contains_key(one.name())
            };
            Counter::all()
                .all(|one| is_known(one) || !one.proves_loss() || is_excused(one.name(), reasons))
        });
        whole.map(|(camera, _)| *camera)
    }
}

/// All values that an event tells, the oldest first.
pub(crate) fn told_by(body: &EventBody) -> Vec<Told<'_>> {
    let of = |cameras, fault| Told {
        cameras,
        fault,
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
                of(vec![(camera, &fault.after)], Some(fault.as_ref())),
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
    pub(crate) read: Option<Reading>,
    /// Coverage with an explicit date, including an excused counter on a
    /// follower. Only a real reading can also update `read`.
    pub(crate) covered: Option<HostNanos>,
    /// When it could begin again, and what was known before. A line can still
    /// tell a value from that time.
    restarted: Option<HostNanos>,
    before: Option<Known>,
}

#[derive(Debug)]
struct Known {
    value: u64,
    /// When the recorder read it first.
    since: Option<HostNanos>,
    logged: Option<HostNanos>,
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
        let both = from.reading.zip(self.read);
        let logged = both.map(|(at_end, now)| at_end.logged.min(now.logged));
        let reading = both.map(|(at_end, now)| at_end.through.min(now.through));
        let level = if from.time < self.restarted {
            &mut self.before
        } else {
            &mut self.known
        };
        let known = level.get_or_insert(Known {
            value: found,
            since: from.time,
            logged,
            lowest: found,
            highest: found,
            reading,
        });
        let unexplained = (known.value, known.reading.min(reading));
        let was_known = (known.lowest..=known.highest).contains(&found);
        let is_older =
            from.latest < known.logged || !counter.can_fall() && was_known && logged < known.since;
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
            (known.value, known.since, known.logged, known.reading) =
                (found, from.time, logged, reading);
        }
        (!is_known).then_some(unexplained)
    }

    /// Notes that the counter can begin again at this time.
    pub(crate) fn restart(&mut self, time: HostNanos) {
        self.covered = None;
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
/// from a camera that follows another one. Any other reason tells of a failure.
pub(crate) fn is_excused(name: &str, reasons: Option<&BTreeMap<String, String>>) -> bool {
    let of_generator = [
        "frame_trigger_missed_count",
        "missing_camera_response_count",
    ];
    let reason = reasons.and_then(|all| all.get(name));
    of_generator.contains(&name) && reason.is_some_and(|reason| is_of_follower(reason))
}

/// Whether a reason is the one that the recorder gives for a follower. It names
/// the two signals, which depend on the camera.
fn is_of_follower(reason: &str) -> bool {
    let after_route = reason.strip_prefix("CXP route ");
    let statistics = " uses another process; local PulseGenerator0 statistics for ";
    let signals = after_route.and_then(|rest| rest.split_once(statistics));
    signals.is_some_and(|(_, rest)| {
        rest.ends_with(
            " cannot establish missed Frame Triggers or missing camera responses on that route",
        )
    })
}

/// Counters with a value, or excused on a follower. The latter cover
/// their camera without proving anything about an actual counter rise.
pub(crate) fn read(event: &IntegrityCounters) -> impl Iterator<Item = (&str, Counter, bool)> {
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
        let reasons = event.unavailable_reasons.get(camera);
        Counter::all().filter_map(move |counter| {
            let has_value = !missing.contains(counter.name());
            (are_known && (has_value || is_excused(counter.name(), reasons))).then_some((
                camera.as_str(),
                counter,
                has_value,
            ))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const OVERFLOWS: &str = "overflow_count";
    const VIOLATIONS: &str = "period_limit_violations";

    fn read_at(time: u64) -> Reading {
        Reading {
            logged: HostNanos(time),
            through: HostNanos(time),
        }
    }

    fn between(reading: u64, time: u64) -> Moment {
        let time = Some(HostNanos(time));
        Moment {
            time,
            reading: Some(read_at(reading)),
            latest: time,
        }
    }

    fn level() -> Level {
        Level {
            read: Some(read_at(1000)),
            ..Level::default()
        }
    }

    /// What is wrong with the last of these values, each with the times between
    /// which the recorder read it.
    fn last(name: &str, values: &[(u64, u64, u64)]) -> Option<(u64, Option<HostNanos>)> {
        let mut level = level();
        let counter = Counter::named(name).unwrap();
        let take = |&(value, reading, time)| level.take(counter, value, between(reading, time));
        values.iter().map(take).last().unwrap()
    }

    #[test]
    fn a_value_is_compared_with_the_last_known_one() {
        let since = |value, reading| Some((value, Some(HostNanos(reading))));
        for (name, values, expected) in [
            (OVERFLOWS, &[(4, 5, 6), (4, 20, 21)][..], None),
            (OVERFLOWS, &[(4, 5, 6), (7, 20, 21)], since(4, 5)),
            // It was still the same at the later reading.
            (
                OVERFLOWS,
                &[(4, 5, 6), (4, 20, 21), (7, 30, 31)],
                since(4, 20),
            ),
            (OVERFLOWS, &[(4, 5, 6), (3, 20, 21)], since(4, 5)),
            (VIOLATIONS, &[(4, 5, 6), (3, 20, 21)], None),
            (VIOLATIONS, &[(4, 5, 6), (7, 20, 21)], since(4, 5)),
            // These lines come late.
            (OVERFLOWS, &[(4, 20, 21), (7, 5, 6)], since(4, 5)),
            (OVERFLOWS, &[(4, 20, 21), (3, 5, 6)], since(4, 5)),
            (VIOLATIONS, &[(4, 20, 21), (7, 5, 6)], None),
            (VIOLATIONS, &[(4, 20, 21), (3, 5, 6)], since(4, 5)),
            // Nothing tells whether the value is the older one.
            (VIOLATIONS, &[(4, 5, 6), (3, 7, 8), (4, 7, 9)], since(3, 7)),
            (OVERFLOWS, &[(4, 5, 6), (7, 20, 21), (4, 19, 22)], None),
        ] {
            assert_eq!(last(name, values), expected, "{name} {values:?}");
        }
    }

    #[test]
    fn a_reading_without_the_counter_proves_no_value() {
        let mut level = Level {
            read: Some(read_at(3)),
            ..Level::default()
        };
        let counter = Counter::named(OVERFLOWS).unwrap();
        assert_eq!(level.take(counter, 4, between(20, 21)), None);
        let found = level.take(counter, 7, between(30, 31));
        assert_eq!(found, Some((4, Some(HostNanos(3)))));
    }

    /// A line can come so late that the counters have begun again.
    #[test]
    fn a_value_from_before_a_new_start_is_compared_with_the_ones_before_it() {
        let counter = Counter::named(OVERFLOWS).unwrap();
        for [first, second] in [[9, 0], [0, 9]] {
            let mut level = level();
            for (value, time) in [(first, 5), (second, 15), (2, 25)] {
                assert_eq!(level.take(counter, value, between(time, time + 1)), None);
                level.restart(HostNanos(time + 5));
            }
            assert_eq!(level.take(counter, 1, between(35, 36)), None);
            assert_eq!(level.take(counter, first, between(5, 7)), None);
            assert!(level.take(counter, 10, between(6, 8)).is_some());
            // The new values are not concerned.
            assert_eq!(level.take(counter, 1, between(36, 37)), None);
        }
    }

    #[test]
    fn only_legacy_faults_can_report_a_wrapped_increment() {
        use serde_json::json;
        let check = |name: &str,
                     before: u64,
                     after: Option<u64>,
                     why: Option<&str>,
                     told: Option<u64>,
                     unknown: bool| {
            let mut fault = TransportFault {
                camera_id: "SYN-A".into(),
                increments: told
                    .into_iter()
                    .map(|count| (name.to_owned(), count))
                    .collect(),
                unknown_increments: Some(unknown.then(|| name.to_owned()).into_iter().collect()),
                before: TransportCounters::default(),
                after: TransportCounters::default(),
            };
            if let Some(reason) = why {
                fault
                    .after
                    .unavailable_reasons
                    .insert(name.into(), reason.into());
            }
            // The monitor emits a fault only if at least one counter rose.
            fault.before.camera_frame_corrupt_count = Some(0);
            fault.after.camera_frame_corrupt_count = Some(1);
            fault
                .increments
                .insert("camera_frame_corrupt_count".into(), 1);
            let mut line = serde_json::to_value(fault).unwrap();
            line["before"][name] = json!(before);
            line["after"][name] = json!(after);
            wrong_increment(&serde_json::from_value(line).unwrap()).is_none()
        };
        assert!(check(OVERFLOWS, 4094, Some(1), None, None, true));
        assert!(!check(OVERFLOWS, 4094, Some(1), None, Some(61_443), false));
        assert!(!check(OVERFLOWS, 4094, Some(1), None, Some(61_443), true));
        assert!(!check(OVERFLOWS, 1, Some(2), None, None, true));
        assert!(!check(OVERFLOWS, 1, Some(1), None, None, true));
        assert!(!check(VIOLATIONS, 1, Some(0), None, None, true));
        assert!(check(VIOLATIONS, 0, Some(1), None, Some(1), false));
        let lost = "camera_frame_lost_count";
        let overflow = Some(TransportCounters::OVERFLOWED);
        assert!(check(lost, 7, None, overflow, None, true));
        assert!(!check(lost, 7, None, overflow, None, false));
        assert!(!check(lost, 7, Some(1), overflow, None, true));
        assert!(!check(lost, 7, None, Some("unread"), None, true));
        assert!(!check(lost, 7, None, None, None, true));
        assert!(!check(lost, 7, None, overflow, Some(1), false));
        assert!(check(lost, 1, Some(70_000), None, Some(69_999), false));
        assert!(!check(lost, 1, Some(70_000), None, Some(4463), false));
        let software = "frame_trigger_missed_count";
        assert!(check(software, 8, Some(3), None, Some(3), false));
        assert!(check(software, 8, Some(0), None, None, false));
        assert!(!check(software, 8, Some(3), None, None, true));
    }

    #[test]
    fn only_a_missing_field_denotes_a_legacy_fault() {
        let mut line = serde_json::json!({
            "camera_id": "SYN-A", "increments": {},
            "before": TransportCounters::default(), "after": TransportCounters::default()
        });
        let legacy = serde_json::from_value::<TransportFault>(line.clone()).unwrap();
        assert_eq!(serde_json::to_value(&legacy).unwrap(), line);
        assert_eq!(wrong_increment(&legacy), None);
        line["unknown_increments"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<TransportFault>(line.clone()).is_err());
        line["unknown_increments"] = serde_json::json!([]);
        // With the monitor format, a fault must report at least one rise.
        assert!(wrong_increment(&serde_json::from_value(line.clone()).unwrap()).is_some());
        line["unknown_increments"] = serde_json::json!([OVERFLOWS]);
        line["after"]["unavailable_reasons"][OVERFLOWS] =
            serde_json::json!(TransportCounters::OVERFLOWED);
        // No known value before the overflow, so this cannot prove a rise.
        assert_eq!(
            wrong_increment(&serde_json::from_value(line).unwrap()),
            Some(OVERFLOWS)
        );
    }

    /// Older recorders calculate with 16 bits.
    #[test]
    fn an_increment_can_go_beyond_the_highest_value() {
        for (before, after, told, is_right) in [
            (4094, 1, 61_443, true),
            (65_535, 3, 4, true),
            (65_535, 3, 5, false),
            (2, 70_000, 69_998, true),
            (2, 5, 4, false),
        ] {
            let counters = |value: u64| {
                serde_json::json!({"overflow_count": value, "unavailable_reasons": {},
                    "raw_diagnostics": {}})
            };
            let fault = serde_json::json!({"camera_id": "SYN-A", "before": counters(before),
                "after": counters(after), "increments": {"overflow_count": told}});
            let found = wrong_increment(&serde_json::from_value(fault).unwrap());
            assert_eq!(found.is_none(), is_right, "{before} {after} {told}");
        }
    }
}
