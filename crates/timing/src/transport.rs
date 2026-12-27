use std::fmt;

/// Counters of the frame grabber for one camera.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TransportCounter {
    PacketBufferOverflow,
    CameraFrameLost,
    CameraFrameCorrupt,
    TriggerAckMissing,
    PeriodLimitViolation,
    TriggerInput,
    CameraTriggerOutput,
    FrameTriggerMissed,
    MissingCameraResponse,
}

/// What an increase of a counter means.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Meaning {
    Fault,
    /// Also happens when every frame arrives, so the pulse audit has to decide.
    Suspicion,
    Information,
}

impl TransportCounter {
    pub const ALL: [Self; 9] = [
        Self::PacketBufferOverflow,
        Self::CameraFrameLost,
        Self::CameraFrameCorrupt,
        Self::TriggerAckMissing,
        Self::PeriodLimitViolation,
        Self::TriggerInput,
        Self::CameraTriggerOutput,
        Self::FrameTriggerMissed,
        Self::MissingCameraResponse,
    ];

    /// Field name in events and recordings.
    pub const fn name(self) -> &'static str {
        match self {
            Self::PacketBufferOverflow => "overflow_count",
            Self::CameraFrameLost => "camera_frame_lost_count",
            Self::CameraFrameCorrupt => "camera_frame_corrupt_count",
            Self::TriggerAckMissing => "trigger_ack_missing_count",
            Self::PeriodLimitViolation => "period_limit_violations",
            Self::TriggerInput => "trigger_input_count",
            Self::CameraTriggerOutput => "camera_trigger_output_count",
            Self::FrameTriggerMissed => "frame_trigger_missed_count",
            Self::MissingCameraResponse => "missing_camera_response_count",
        }
    }

    /// Largest value the counter can show, from the applet manual. The missed
    /// Frame Triggers are events that the driver library counts itself.
    pub const fn maximum(self) -> u64 {
        match self {
            Self::PacketBufferOverflow | Self::TriggerAckMissing => (1 << 12) - 1,
            Self::CameraFrameLost | Self::CameraFrameCorrupt => (1 << 24) - 1,
            Self::TriggerInput | Self::CameraTriggerOutput => (1 << 16) - 1,
            Self::PeriodLimitViolation | Self::MissingCameraResponse => 1,
            Self::FrameTriggerMissed => u64::MAX,
        }
    }

    /// The hardware reports separately that the counter exceeded its maximum.
    /// For the others the manual does not say whether they wrap or stop.
    const fn has_overflow_flag(self) -> bool {
        matches!(
            self,
            Self::CameraFrameLost | Self::CameraFrameCorrupt | Self::TriggerAckMissing
        )
    }

    /// Counted by the driver library and not by the hardware. It starts again at
    /// 0 with the library and never wraps.
    const fn is_software_count(self) -> bool {
        matches!(self, Self::FrameTriggerMissed)
    }

    /// A state that is set and cleared, not a number of events.
    const fn is_flag(self) -> bool {
        self.maximum() == 1
    }

    const fn meaning(self) -> Meaning {
        match self {
            Self::TriggerInput | Self::CameraTriggerOutput => Meaning::Information,
            Self::TriggerAckMissing | Self::MissingCameraResponse => Meaning::Suspicion,
            _ => Meaning::Fault,
        }
    }

    /// Whether an increase alone proves a loss.
    pub const fn is_fault(self) -> bool {
        matches!(self.meaning(), Meaning::Fault)
    }

    /// These two watch the generator of the same channel. A camera that follows
    /// another generator reports on its own unused one.
    const fn watches_own_generator(self) -> bool {
        matches!(self, Self::FrameTriggerMissed | Self::MissingCameraResponse)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CounterReading {
    Value(u64),
    /// The overflow flag is set, so the number means nothing.
    Overflowed,
    #[default]
    Unavailable,
}

/// The entry of a camera in a counter that lists all connectors, such as the
/// missing trigger acknowledgements. Connectors are numbered from 1.
pub fn connector_reading(values: &[CounterReading], connector: u8) -> CounterReading {
    usize::from(connector)
        .checked_sub(1)
        .and_then(|index| values.get(index))
        .copied()
        .unwrap_or_default()
}

/// All counters of one camera at one moment. Counters that are not set are
/// unavailable, which is not the same as zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CounterSample([CounterReading; TransportCounter::ALL.len()]);

impl CounterSample {
    #[must_use]
    pub fn with(mut self, counter: TransportCounter, reading: CounterReading) -> Self {
        self.0[counter as usize] = match reading {
            CounterReading::Value(value) if value > counter.maximum() => CounterReading::Overflowed,
            reading => reading,
        };
        self
    }

    pub fn get(&self, counter: TransportCounter) -> CounterReading {
        self.0[counter as usize]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PulseRole {
    /// The channel generates the Frame Triggers of the group.
    Generator,
    /// The camera receives the pulses of another channel.
    Follower,
}

/// How many events an increase stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventCount {
    /// The smallest number that explains the change.
    AtLeast(u64),
    /// The counter overflowed or fell, which proves events but not how many.
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CounterIncrease {
    pub counter: TransportCounter,
    pub events: EventCount,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnobservableReason {
    NotRead,
    /// The counter watches a generator that this camera does not use.
    OtherGenerator,
    Overflowed,
    /// The counter stands at its maximum and may not show further events.
    AtMaximum,
}

impl fmt::Display for UnobservableReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotRead => "the counter could not be read",
            Self::OtherGenerator => "the pulses of this camera come from another channel",
            Self::Overflowed => "the counter overflowed",
            Self::AtMaximum => "the counter is at its maximum",
        })
    }
}

/// A counter that currently cannot show new events. This is not a fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unobservable {
    pub counter: TransportCounter,
    pub reason: UnobservableReason,
    /// The value as read, for diagnosis only.
    pub raw: CounterReading,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportFault {
    pub camera: usize,
    /// The counters that prove the fault.
    pub increases: Vec<CounterIncrease>,
    /// Last known values of all counters before this sample. A counter that
    /// cannot say anything about this camera is unavailable here and in `after`.
    pub before: CounterSample,
    pub after: CounterSample,
}

impl TransportFault {
    /// Fault code of the session event.
    pub const KIND: &'static str = "transport";
    /// Reason for the operator.
    pub const REASON: &'static str = "transport fault evidence increased";
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[must_use]
pub struct TransportReport {
    pub fault: Option<TransportFault>,
    /// Increases that do not prove a loss. Pulses and frames have to be compared
    /// before anything is concluded from them.
    pub suspicions: Vec<CounterIncrease>,
    pub unobservable: Vec<Unobservable>,
}

/// Finds increases of the transport counters since the last known values.
///
/// The first value of a counter is its baseline, so old events are not a fault.
/// A sample that could not be read is simply not fed: the next one is compared
/// with the last known values.
#[derive(Debug)]
pub struct TransportMonitor {
    cameras: Vec<CameraCounters>,
    responses_settled: bool,
}

#[derive(Debug)]
struct CameraCounters {
    role: PulseRole,
    known: CounterSample,
}

impl TransportMonitor {
    pub fn new(roles: &[PulseRole]) -> Self {
        let cameras = roles.iter().map(|&role| CameraCounters {
            role,
            known: CounterSample::default(),
        });
        Self {
            cameras: cameras.collect(),
            responses_settled: false,
        }
    }

    /// Call before pulses start again. Starting raises the missing-response flag
    /// although every frame arrives, so that counter gets a new baseline. All
    /// others keep theirs.
    pub fn pulses_starting(&mut self) {
        self.responses_settled = false;
        for camera in &mut self.cameras {
            camera.known = camera.known.with(
                TransportCounter::MissingCameraResponse,
                CounterReading::Unavailable,
            );
        }
    }

    /// Call when the first complete group since the start has been received.
    pub fn first_group_received(&mut self) {
        self.responses_settled = true;
    }

    pub fn observe(&mut self, camera: usize, sample: &CounterSample) -> TransportReport {
        let state = &mut self.cameras[camera];
        let mut report = TransportReport::default();
        let before = state.known;
        let mut after = *sample;
        let mut faults = Vec::new();
        for counter in TransportCounter::ALL {
            let raw = sample.get(counter);
            if state.role == PulseRole::Follower && counter.watches_own_generator() {
                report.unobservable.push(Unobservable {
                    counter,
                    reason: UnobservableReason::OtherGenerator,
                    raw,
                });
                after = after.with(counter, CounterReading::Unavailable);
                continue;
            }
            if let Some(reason) = unobservable_reason(counter, raw) {
                report.unobservable.push(Unobservable {
                    counter,
                    reason,
                    raw,
                });
            }
            let baseline_pending =
                counter == TransportCounter::MissingCameraResponse && !self.responses_settled;
            if raw == CounterReading::Unavailable || baseline_pending {
                continue;
            }
            let increase = increase(counter, state.known.get(counter), raw);
            state.known = state.known.with(counter, raw);
            match counter.meaning() {
                Meaning::Fault => faults.extend(increase),
                Meaning::Suspicion => report.suspicions.extend(increase),
                Meaning::Information => {}
            }
        }
        if !faults.is_empty() {
            report.fault = Some(TransportFault {
                camera,
                increases: faults,
                before,
                after,
            });
        }
        report
    }
}

fn unobservable_reason(
    counter: TransportCounter,
    reading: CounterReading,
) -> Option<UnobservableReason> {
    match reading {
        CounterReading::Unavailable => Some(UnobservableReason::NotRead),
        CounterReading::Overflowed => Some(UnobservableReason::Overflowed),
        CounterReading::Value(value)
            if value == counter.maximum()
                && !counter.has_overflow_flag()
                && counter.meaning() != Meaning::Information =>
        {
            Some(UnobservableReason::AtMaximum)
        }
        CounterReading::Value(_) => None,
    }
}

fn increase(
    counter: TransportCounter,
    known: CounterReading,
    after: CounterReading,
) -> Option<CounterIncrease> {
    let CounterReading::Value(before) = known else {
        return None;
    };
    let events = match after {
        CounterReading::Value(value) if value > before => EventCount::AtLeast(value - before),
        CounterReading::Value(value) if value == before || counter.is_flag() => return None,
        CounterReading::Value(0) if counter.is_software_count() => return None,
        CounterReading::Value(value) if counter.is_software_count() => EventCount::AtLeast(value),
        CounterReading::Value(_) | CounterReading::Overflowed => EventCount::Unknown,
        CounterReading::Unavailable => return None,
    };
    Some(CounterIncrease { counter, events })
}

#[cfg(test)]
mod tests {
    use super::*;
    use CounterReading::{Overflowed, Unavailable, Value};
    use EventCount::{AtLeast, Unknown};
    use TransportCounter::*;

    /// A camera without any events and with every counter readable.
    fn clean() -> CounterSample {
        TransportCounter::ALL
            .into_iter()
            .fold(CounterSample::default(), |sample, counter| {
                sample.with(counter, Value(0))
            })
    }

    fn running(roles: &[PulseRole]) -> TransportMonitor {
        let mut monitor = TransportMonitor::new(roles);
        monitor.first_group_received();
        monitor
    }

    /// Feeds readings of one counter to a generating camera and returns the
    /// number of events of each fault.
    fn faults(counter: TransportCounter, readings: &[CounterReading]) -> Vec<Option<EventCount>> {
        let mut monitor = running(&[PulseRole::Generator]);
        let observe = |&reading| {
            let report = monitor.observe(0, &clean().with(counter, reading));
            let increases = report.fault?.increases;
            assert_eq!(increases.len(), 1);
            assert_eq!(increases[0].counter, counter);
            Some(increases[0].events)
        };
        readings.iter().map(observe).collect()
    }

    #[test]
    fn only_increases_after_the_baseline_are_faults() {
        let readings = [Value(7), Value(7), Value(9), Value(9)];
        for counter in [
            PacketBufferOverflow,
            CameraFrameLost,
            CameraFrameCorrupt,
            FrameTriggerMissed,
        ] {
            assert_eq!(
                faults(counter, &readings),
                [None, None, Some(AtLeast(2)), None]
            );
        }
        for counter in [TriggerInput, CameraTriggerOutput, TriggerAckMissing] {
            assert_eq!(faults(counter, &readings), [None; 4]);
        }
    }

    /// The image can have arrived nevertheless.
    #[test]
    fn a_missing_trigger_acknowledgement_is_only_a_suspicion() {
        let mut monitor = running(&[PulseRole::Follower]);
        let sample = |count| clean().with(TriggerAckMissing, Value(count));
        assert_eq!(monitor.observe(0, &sample(7)).suspicions, []);
        let report = monitor.observe(0, &sample(9));
        assert_eq!(report.fault, None);
        let counters = report.suspicions.iter().map(|rise| rise.counter);
        assert_eq!(counters.collect::<Vec<_>>(), [TriggerAckMissing]);
    }

    #[test]
    fn a_counter_that_fell_or_overflowed_proves_events_of_unknown_number() {
        assert_eq!(
            faults(PacketBufferOverflow, &[Value(4095), Value(3), Value(3)]),
            [None, Some(Unknown), None]
        );
        assert_eq!(
            faults(CameraFrameLost, &[Value(5), Overflowed, Overflowed]),
            [None, Some(Unknown), None]
        );
        // The first reading is already unknown, so nothing can be concluded.
        assert_eq!(
            faults(CameraFrameCorrupt, &[Overflowed, Overflowed, Value(1)]),
            [None, None, None]
        );
    }

    #[test]
    fn a_value_wider_than_the_counter_is_not_a_number() {
        for (counter, widest) in [
            (PacketBufferOverflow, 4095),
            (TriggerAckMissing, 4095),
            (CameraFrameLost, 16_777_215),
            (CameraFrameCorrupt, 16_777_215),
            (CameraTriggerOutput, 65_535),
        ] {
            let sample = |value| CounterSample::default().with(counter, Value(value));
            assert_eq!(sample(widest).get(counter), Value(widest));
            assert_eq!(sample(widest + 1).get(counter), Overflowed);
        }
    }

    #[test]
    fn a_full_counter_without_overflow_flag_is_reported_as_blind() {
        let mut monitor = running(&[PulseRole::Generator]);
        let sample = clean()
            .with(PacketBufferOverflow, Value(4095))
            .with(TriggerAckMissing, Value(4095));
        assert_eq!(
            monitor.observe(0, &sample).unobservable,
            [Unobservable {
                counter: PacketBufferOverflow,
                reason: UnobservableReason::AtMaximum,
                raw: Value(4095),
            }]
        );
    }

    #[test]
    fn a_failed_read_keeps_the_older_baseline() {
        assert_eq!(
            faults(CameraFrameCorrupt, &[Value(4), Unavailable, Value(5)]),
            [None, None, Some(AtLeast(1))]
        );
    }

    #[test]
    fn a_cleared_flag_is_not_a_fault_and_can_be_raised_again() {
        assert_eq!(
            faults(
                PeriodLimitViolation,
                &[Value(1), Value(0), Value(1), Value(1)]
            ),
            [None, None, Some(AtLeast(1)), None]
        );
    }

    #[test]
    fn a_follower_cannot_report_on_a_generator_it_does_not_use() {
        let mut monitor = running(&[PulseRole::Generator, PulseRole::Follower]);
        let _ = monitor.observe(1, &clean());
        let raised = clean()
            .with(FrameTriggerMissed, Value(5))
            .with(MissingCameraResponse, Value(1));
        let report = monitor.observe(1, &raised);
        assert_eq!((report.fault, report.suspicions), (None, vec![]));
        let unobservable = |counter, raw| Unobservable {
            counter,
            reason: UnobservableReason::OtherGenerator,
            raw,
        };
        assert_eq!(
            report.unobservable,
            [
                unobservable(FrameTriggerMissed, Value(5)),
                unobservable(MissingCameraResponse, Value(1)),
            ]
        );
    }

    #[test]
    fn a_missing_response_is_left_to_the_audit_and_ignored_during_a_start() {
        let mut monitor = TransportMonitor::new(&[PulseRole::Generator]);
        let raised = clean().with(MissingCameraResponse, Value(1));
        let suspicions = |monitor: &mut TransportMonitor, sample: CounterSample| {
            let report = monitor.observe(0, &sample);
            assert_eq!(report.fault, None);
            report.suspicions.len()
        };
        for _start in 0..2 {
            monitor.pulses_starting();
            assert_eq!(suspicions(&mut monitor, clean()), 0);
            assert_eq!(suspicions(&mut monitor, raised), 0);
            monitor.first_group_received();
            assert_eq!(suspicions(&mut monitor, raised), 0);
        }
        assert_eq!(suspicions(&mut monitor, clean()), 0);
        assert_eq!(suspicions(&mut monitor, raised), 1);
    }

    #[test]
    fn a_restart_of_the_pulses_keeps_the_other_baselines() {
        let mut monitor = running(&[PulseRole::Generator]);
        let _ = monitor.observe(0, &clean());
        monitor.pulses_starting();
        let report = monitor.observe(0, &clean().with(CameraFrameLost, Value(1)));
        assert!(report.fault.is_some());
    }

    #[test]
    fn acknowledgements_are_listed_by_connector() {
        let values = [Value(11), Value(22), Value(33), Overflowed];
        assert_eq!(connector_reading(&values, 3), Value(33));
        assert_eq!(connector_reading(&values, 4), Overflowed);
        assert_eq!(connector_reading(&values, 0), Unavailable);
        assert_eq!(connector_reading(&values, 5), Unavailable);
    }

    #[test]
    fn a_library_that_counts_from_zero_again_is_not_a_fault() {
        assert_eq!(
            faults(
                FrameTriggerMissed,
                &[Value(5), Value(0), Value(2), Value(1)]
            ),
            [None, None, Some(AtLeast(2)), Some(AtLeast(1))]
        );
    }

    #[test]
    fn a_fault_shows_all_counters_before_and_after() {
        let mut monitor = running(&[PulseRole::Generator, PulseRole::Follower]);
        let first = clean()
            .with(CameraTriggerOutput, Value(50))
            .with(MissingCameraResponse, Value(1));
        let second = first
            .with(CameraTriggerOutput, Value(52))
            .with(PacketBufferOverflow, Value(2))
            .with(CameraFrameLost, Overflowed);
        let _ = monitor.observe(1, &first);
        let fault = monitor.observe(1, &second).fault.unwrap();
        assert_eq!(
            fault.increases,
            [
                CounterIncrease {
                    counter: PacketBufferOverflow,
                    events: AtLeast(2)
                },
                CounterIncrease {
                    counter: CameraFrameLost,
                    events: Unknown
                },
            ]
        );
        // A follower says nothing about its own unused generator.
        let visible = |sample: CounterSample| {
            sample
                .with(FrameTriggerMissed, Unavailable)
                .with(MissingCameraResponse, Unavailable)
        };
        assert_eq!(fault.before, visible(first));
        assert_eq!(fault.after, visible(second));
    }
}
