//! The transport counters of the board as events and faults.

use std::time::Duration;

use cam_recorder_camera_protocol::{CameraCounters, CounterReading, CounterReport};
use cam_recorder_events::{
    Fault, FaultEvidence, HostNanos, IntegrityCounters, PerCamera, TransportCounters,
    TransportFault as FaultEvent,
};
use cam_recorder_timing::{
    CounterReading as Reading, CounterSample, EventCount, PulseRole, TransportCounter,
    TransportFault, TransportMonitor,
};

use crate::plan::Cameras;

/// A counter of the board that no rule looks at.
type Diagnostic = (&'static str, fn(&CameraCounters) -> &CounterReading);

const DIAGNOSTICS: [Diagnostic; 4] = [
    ("skipped_trigger_count", |all| &all.triggers_skipped),
    ("corrected_packet_error_count", |all| &all.errors_corrected),
    ("uncorrected_packet_error_count", |all| {
        &all.errors_uncorrected
    }),
    ("packet_checksum_error_count", |all| &all.crc_errors),
];

pub(crate) struct Counters {
    monitor: TransportMonitor,
    /// For each camera, why the counters of its own generator say nothing.
    other_generator: Vec<Option<String>>,
    /// The last report about each camera.
    last: Option<Vec<TransportCounters>>,
    /// When it was made.
    reported: Option<HostNanos>,
    /// How long the camera process had been at work then.
    reported_after: Duration,
    /// For each camera, the last good reading of each counter. Only those are in here whose rise
    /// is a fault. One that never had a value cannot show a rise, so nobody waits for it.
    read: Vec<[Option<GoodReading>; TransportCounter::ALL.len()]>,
    /// Whether the board has missed answers of the camera to triggers in this acquisition.
    misses_answers: Vec<bool>,
}

#[derive(Clone, Copy)]
struct GoodReading {
    at: HostNanos,
    /// How long the camera process had been at work when it came.
    after: Duration,
}

/// What a report shows.
pub(crate) struct CounterFindings {
    pub event: IntegrityCounters,
    /// Each with the time after which it happened.
    pub faults: Vec<(Fault, HostNanos)>,
}

impl Counters {
    /// The pulses are about to start.
    pub fn new(cameras: &Cameras) -> Self {
        let mut monitor = TransportMonitor::new(&cameras.roles);
        monitor.pulses_starting();
        let generator = signal(cameras.generator_channel);
        let roles = cameras.roles.iter().zip(&cameras.channels);
        let other_generator = roles.map(|(role, &channel)| {
            (*role == PulseRole::Follower).then(|| {
                format!(
                    "CXP route {generator} uses another process; local PulseGenerator0 \
                     statistics for {} cannot establish missed Frame Triggers or missing \
                     camera responses on that route",
                    signal(channel)
                )
            })
        });
        Self {
            monitor,
            other_generator: other_generator.collect(),
            last: None,
            reported: None,
            reported_after: Duration::ZERO,
            read: vec![[None; TransportCounter::ALL.len()]; cameras.ids.len()],
            misses_answers: vec![false; cameras.ids.len()],
        }
    }

    pub fn first_group_received(&mut self) {
        self.monitor.first_group_received();
    }

    /// `worked` is how long the camera process has been at work.
    pub fn observe(
        &mut self,
        cameras: &Cameras,
        report: &CounterReport,
        worked: Duration,
    ) -> CounterFindings {
        let mut faults = Vec::new();
        let mut last = Vec::new();
        let missing = CameraCounters::unavailable("the camera process did not report it");
        for (index, name) in cameras.names.iter().enumerate() {
            let counters = report.cameras.get(name).unwrap_or(&missing);
            let sample = sample(counters);
            let found = self.monitor.observe(index, &sample);
            let mut rises = found.suspicions.iter();
            self.misses_answers[index] |=
                rises.any(|rise| rise.counter == TransportCounter::TriggerAckMissing);
            if let Some(fault) = found.fault {
                let increases = fault.increases.iter();
                let read = increases.filter_map(|rise| self.read[index][rise.counter as usize]);
                let since = read.map(|read| read.at).min().unwrap_or(HostNanos(0));
                faults.push((self.to_event(&fault, cameras), since));
            }
            for counter in TransportCounter::ALL {
                let is_known = counter.is_fault()
                    && matches!(sample.get(counter), Reading::Value(_))
                    && (self.other_generator[index].is_none() || !watches_generator(counter));
                if is_known {
                    self.read[index][counter as usize] = Some(GoodReading {
                        at: HostNanos(report.at.0),
                        after: worked,
                    });
                }
            }
            let values = self.values(index, counters);
            let reasons = &values.unavailable_reasons;
            let names: Vec<String> = reasons.keys().cloned().collect();
            last.push((values, names));
        }
        let reasons = last
            .iter()
            .map(|(values, _)| values.unavailable_reasons.clone());
        let raw = last
            .iter()
            .map(|(values, _)| values.raw_diagnostics.clone());
        let event = IntegrityCounters {
            sampled_at_ns: Some(HostNanos(report.at.0)),
            error: None,
            unavailable: cameras.by_id(last.iter().map(|(_, names)| names.clone())),
            unavailable_reasons: cameras.by_id(reasons),
            raw_diagnostics: cameras.by_id(raw),
        };
        self.reported = Some(HostNanos(report.at.0));
        self.reported_after = worked;
        self.last = Some(last.into_iter().map(|(values, _)| values).collect());
        CounterFindings { event, faults }
    }

    /// Every counter has shown what happened before this. It stays behind the last report if
    /// that had no value for a counter that had one before.
    pub fn counted_until(&self) -> Option<HostNanos> {
        let read = self.read.iter().flatten().flatten().map(|read| read.at);
        read.chain(self.reported).min()
    }

    /// A counter that the last report had no value for, although there was one before.
    pub fn unread(&self, cameras: &Cameras) -> Option<String> {
        self.find(cameras, |read| Some(read.at) < self.reported)
    }

    /// What was not read for too long. A counter counts by itself, so it makes no difference
    /// whether others are read in the meantime.
    pub fn overdue(&self, cameras: &Cameras, is: impl Fn(Duration) -> bool) -> Option<String> {
        if is(self.reported_after) {
            return Some("the counters of the board".into());
        }
        self.find(cameras, |read| is(read.after))
    }

    /// The first counter whose last good reading is like this.
    fn find(&self, cameras: &Cameras, is: impl Fn(&GoodReading) -> bool) -> Option<String> {
        let mut read = self.read.iter().zip(&cameras.ids);
        read.find_map(|(read, id)| {
            let is_it =
                |counter: &TransportCounter| read[*counter as usize].as_ref().is_some_and(&is);
            let counter = TransportCounter::ALL.into_iter().find(is_it)?;
            Some(format!("{} of camera {id}", counter.name()))
        })
    }

    /// The last report.
    pub fn last(&self, cameras: &Cameras) -> Option<PerCamera<TransportCounters>> {
        let last = self.last.as_ref()?;
        Some(cameras.by_id(last.iter().cloned()))
    }

    pub fn misses_answers(&self, camera: usize) -> bool {
        self.misses_answers[camera]
    }

    fn to_event(&self, fault: &TransportFault, cameras: &Cameras) -> Fault {
        let of = |sample: &CounterSample| {
            let mut counters = TransportCounters::default();
            for counter in TransportCounter::ALL {
                match sample.get(counter) {
                    Reading::Value(value) => *value_of(&mut counters, counter) = Some(value),
                    Reading::Overflowed => self.explain(
                        &mut counters,
                        fault.camera,
                        counter,
                        TransportCounters::OVERFLOWED,
                    ),
                    Reading::Unavailable => self.explain(
                        &mut counters,
                        fault.camera,
                        counter,
                        "the counter could not be read",
                    ),
                }
            }
            counters
        };
        let mut increments = std::collections::BTreeMap::new();
        let mut unknown = std::collections::BTreeSet::new();
        for rise in &fault.increases {
            let name = rise.counter.name().to_owned();
            match rise.events {
                EventCount::AtLeast(count) => {
                    increments.insert(name, count);
                }
                EventCount::Unknown => {
                    unknown.insert(name);
                }
            }
        }
        Fault {
            reason: TransportFault::REASON.into(),
            evidence: FaultEvidence::Transport(Box::new(FaultEvent {
                camera_id: cameras.ids[fault.camera].clone(),
                increments,
                unknown_increments: Some(unknown),
                before: of(&fault.before),
                after: of(&fault.after),
            })),
        }
    }

    /// Says why a counter has no value.
    fn explain(
        &self,
        counters: &mut TransportCounters,
        camera: usize,
        counter: TransportCounter,
        reason: &str,
    ) {
        let reason = self.other_generator[camera]
            .as_deref()
            .filter(|_| watches_generator(counter))
            .unwrap_or(reason);
        let reasons = &mut counters.unavailable_reasons;
        reasons.insert(counter.name().into(), reason.into());
    }

    /// As events tell them.
    fn values(&self, camera: usize, counters: &CameraCounters) -> TransportCounters {
        let mut values = TransportCounters {
            raw_diagnostics: DIAGNOSTICS
                .iter()
                .map(|(name, get)| (name.to_string(), raw(get(counters))))
                .collect(),
            ..TransportCounters::default()
        };
        for counter in TransportCounter::ALL {
            let reading = reading(counters, counter);
            let is_other = self.other_generator[camera].is_some() && watches_generator(counter);
            match reading {
                CounterReading::Value(value) if !is_other => {
                    *value_of(&mut values, counter) = Some(*value);
                    continue;
                }
                // The pulses of an idle generator prove nothing, but their number is known.
                CounterReading::Unavailable {
                    raw: Some(value), ..
                } if counter == TransportCounter::CameraTriggerOutput => {
                    *value_of(&mut values, counter) = Some(*value);
                    continue;
                }
                CounterReading::Unavailable { reason, .. } => {
                    self.explain(&mut values, camera, counter, reason);
                }
                CounterReading::Overflowed | CounterReading::Value(_) => {
                    self.explain(&mut values, camera, counter, TransportCounters::OVERFLOWED);
                }
            }
            let diagnostics = &mut values.raw_diagnostics;
            diagnostics.insert(counter.name().into(), raw(reading));
        }
        values
    }
}

/// The pulses of a channel, as the board calls them.
fn signal(channel: u8) -> String {
    let letter = char::from(b'A'.saturating_add(channel));
    format!("Cam{letter}PulseGenerator0RisingEdge")
}

/// Whether a counter compares the images with the pulses of the channel of its camera.
fn watches_generator(counter: TransportCounter) -> bool {
    matches!(
        counter,
        TransportCounter::FrameTriggerMissed | TransportCounter::MissingCameraResponse
    )
}

fn raw(reading: &CounterReading) -> Option<i64> {
    let value = match reading {
        CounterReading::Value(value) => Some(*value),
        CounterReading::Overflowed => None,
        CounterReading::Unavailable { raw, .. } => *raw,
    };
    value.and_then(|value| value.try_into().ok())
}

fn reading(counters: &CameraCounters, counter: TransportCounter) -> &CounterReading {
    match counter {
        TransportCounter::PacketBufferOverflow => &counters.packet_buffer_overflows,
        TransportCounter::CameraFrameLost => &counters.frames_lost,
        TransportCounter::CameraFrameCorrupt => &counters.frames_corrupt,
        TransportCounter::TriggerAckMissing => &counters.trigger_acks_missing,
        TransportCounter::PeriodLimitViolation => &counters.period_limit_exceeded,
        TransportCounter::TriggerInput => &counters.pulses_in,
        TransportCounter::CameraTriggerOutput => &counters.pulses_out,
        TransportCounter::FrameTriggerMissed => &counters.missed_triggers,
        TransportCounter::MissingCameraResponse => &counters.missing_response,
    }
}

fn value_of(counters: &mut TransportCounters, counter: TransportCounter) -> &mut Option<u64> {
    match counter {
        TransportCounter::PacketBufferOverflow => &mut counters.overflow_count,
        TransportCounter::CameraFrameLost => &mut counters.camera_frame_lost_count,
        TransportCounter::CameraFrameCorrupt => &mut counters.camera_frame_corrupt_count,
        TransportCounter::TriggerAckMissing => &mut counters.trigger_ack_missing_count,
        TransportCounter::PeriodLimitViolation => &mut counters.period_limit_violations,
        TransportCounter::TriggerInput => &mut counters.trigger_input_count,
        TransportCounter::CameraTriggerOutput => &mut counters.camera_trigger_output_count,
        TransportCounter::FrameTriggerMissed => &mut counters.frame_trigger_missed_count,
        TransportCounter::MissingCameraResponse => &mut counters.missing_camera_response_count,
    }
}

fn sample(counters: &CameraCounters) -> CounterSample {
    let all = TransportCounter::ALL.into_iter();
    all.fold(CounterSample::default(), |sample, counter| {
        let reading = match reading(counters, counter) {
            CounterReading::Value(value) => Reading::Value(*value),
            CounterReading::Overflowed => Reading::Overflowed,
            CounterReading::Unavailable { .. } => Reading::Unavailable,
        };
        sample.with(counter, reading)
    })
}

/// The number of events since the start, from two values of a counter that wraps after
/// 65,535. It is the one that is closest to `expected`.
pub(crate) fn events_since(start: u64, end: u64, expected: u64) -> u64 {
    let surplus = end.wrapping_sub(start).wrapping_sub(expected) as u16 as i16;
    expected.saturating_add_signed(surplus.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_faults_preserve_the_monitors_known_and_unknown_increases() {
        use CounterReading::{Overflowed, Value};
        use cam_recorder_camera_protocol::MonotonicNanos;
        use cam_recorder_model::CameraName;
        use cam_recorder_timing::{CameraTiming, FrameRate};

        let camera = CameraName::Camera1;
        let cameras = Cameras {
            names: vec![camera],
            ids: vec!["SYN-A".into()],
            timings: vec![CameraTiming::new(100.0, 100.0).unwrap()],
            roles: vec![PulseRole::Generator],
            channels: vec![0],
            generator_channel: 0,
            rate: FrameRate::from_hz(100.0).unwrap(),
            deadline: Duration::from_secs(1),
            quiet: Duration::ZERO,
            reading_interval: Duration::from_secs(1),
        };
        let mut counters = Counters::new(&cameras);
        let mut observe = |at, overflows, lost, corrupt, missed, unconfirmed| {
            let mut values = CameraCounters::unavailable("unread");
            values.packet_buffer_overflows = Value(overflows);
            values.frames_lost = lost;
            values.frames_corrupt = Value(corrupt);
            values.missed_triggers = Value(missed);
            values.trigger_acks_missing = Value(unconfirmed);
            let report = CounterReport {
                at: MonotonicNanos(at),
                cameras: [(camera, values)].into(),
            };
            counters
                .observe(&cameras, &report, Duration::from_nanos(at))
                .faults
        };
        assert!(observe(1, 4094, Value(5), 1, 8, 0).is_empty());
        let faults = observe(2, 1, Overflowed, 70_000, 3, 1);
        assert_eq!(faults.len(), 1);
        let FaultEvidence::Transport(fault) = &faults[0].0.evidence else {
            panic!("expected a transport fault");
        };
        let event = serde_json::to_value(fault).unwrap();
        assert_eq!(
            event["increments"],
            serde_json::json!({
                "camera_frame_corrupt_count": 69_999, "frame_trigger_missed_count": 3
            })
        );
        assert_eq!(
            event["unknown_increments"],
            serde_json::json!(["camera_frame_lost_count", "overflow_count"])
        );
        assert_eq!(fault.after.overflow_count, Some(1));
        assert_eq!(fault.after.camera_frame_lost_count, None);
        assert_eq!(
            fault.after.unavailable_reasons["camera_frame_lost_count"],
            TransportCounters::OVERFLOWED
        );
        assert_eq!(
            serde_json::from_value::<FaultEvent>(event).unwrap(),
            **fault
        );
    }

    #[test]
    fn a_wrapped_counter_tells_the_events_that_come_closest() {
        for (start, end, expected, events) in [
            (100, 103, 3, 3),
            (100, 103, 2, 3),
            (65_530, 4, 10, 10),
            (65_530, 6, 10, 12),
            (7, 7, 65_536, 65_536),
            (7, 5, 131_072, 131_070),
            (7, 9, 0, 2),
        ] {
            assert_eq!(events_since(start, end, expected), events);
        }
    }

    /// Reports accept only this text as a reason without a fault.
    #[test]
    fn a_follower_is_named_by_the_channels() {
        assert_eq!(signal(0), "CamAPulseGenerator0RisingEdge");
        assert_eq!(signal(3), "CamDPulseGenerator0RisingEdge");
    }
}
