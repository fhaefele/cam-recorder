use std::time::Duration;

use cam_recorder_events::HostNanos;

use crate::{
    CameraTiming, Contradiction, Delivery, FrameRate,
    pairing::saturate,
    tolerances::{COUNTER_SPREAD_NS, at_least, signed_ns},
};

/// A frame may end this much sooner than exposure and readout after the counter
/// showed its pulse, except for the first one. This covers the read-back values, the way of
/// the pulse to the camera and the time until the counter shows the start of a pulse.
///
/// The width of the pulse does not matter, because the counter counts the start. That was
/// measured with the applet Acq_QuadCXP12Area 2.4.8.0 and widths up to 150 ms.
///
/// It also covers a frame after which no exposure starts: the last one of a run and the
/// one before a pulse that the camera skips. On the hardware such a frame ends about
/// 0.1 ms, at most 0.17 ms, sooner than the frames around it. A smaller limit could take
/// it for a frame of an earlier pulse.
///
/// It is a bound that measurements support. With two cameras on the hardware at 20 to
/// 700 Hz and exposures from 0.1 ms to nearly the whole period, no frame ended more than
/// 0.1 ms sooner than exposure and readout after its pulse.
const EARLIEST_END_NS: i128 = 200_000;

/// Part of a period by which readings move from pulse to pulse. The golden ratio
/// spreads any number of them evenly, so that some come just before a pulse.
const READING_STEP: f64 = 0.618_034;

/// More frequent readings add nothing.
const SHORTEST_READING_INTERVAL_MS: f64 = 2.0;

/// Shows while pulses run that no camera has skipped one.
///
/// See [`PulseRun`](crate::PulseRun#comparison-while-pulses-run) for the reasoning.
#[derive(Debug)]
pub(crate) struct RunningComparison {
    period_ns: i128,
    /// Most by which the time between two pulses differs from the period.
    drift_ns: i128,
    cameras: Vec<Camera>,
    latest: Option<Transfers>,
    next_pulse: Option<NextPulse>,
    /// The last reading, until a later one shows that the pulses went on.
    unconfirmed: Option<LastReading>,
    /// The pulses have stopped or paused, so they are not regular any more.
    has_ended: bool,
    /// After a fault only contradictions are looked for.
    has_fault: bool,
    /// The first one. Nothing that is shown after it can be trusted.
    contradiction: Option<Contradiction>,
}

#[derive(Debug)]
struct Camera {
    /// Exposure and readout.
    frame_end_ns: i64,
    /// Number of first frames that show one pulse after the other.
    shown: u64,
    last_number: Option<u64>,
    last_end_ns: Option<u64>,
    /// A frame may show an earlier pulse than its group, or the timestamps cannot be true.
    is_lost: bool,
}

impl Camera {
    /// The end of the transfer of the next frame, if it is known and the frame shows the pulse
    /// of its group or a later one. Frames come in the order of their pulses, so this only
    /// needs one new frame in every group. The driver may have lost some in between.
    fn end_ns(&mut self, delivery: Option<Delivery>) -> Option<u64> {
        let number = delivery.map(|delivery| delivery.number);
        let end_ns = delivery.and_then(|delivery| delivery.timestamp_ns);
        let end_ns = end_ns.map(|end| end.0).filter(|&ns| ns > 0);
        // No frame counts as the lowest number.
        self.is_lost |= number <= self.last_number;
        self.is_lost |= end_ns.is_some() && end_ns <= self.last_end_ns;
        self.last_number = number;
        self.last_end_ns = end_ns.or(self.last_end_ns);
        end_ns.filter(|_| !self.is_lost)
    }
}

/// The last group with a frame that says something about its pulse.
#[derive(Debug)]
struct Transfers {
    group: u64,
    /// One entry per camera, see [`Camera::end_ns`].
    ended_ns: Vec<Option<u64>>,
    /// When the program had all frames.
    received: HostNanos,
}

/// The earliest time on the clock of the transfers at which the counter can have shown a
/// pulse. It also holds for all others if whole periods are added, because it leaves room for
/// one that the counter shows sooner than this one.
#[derive(Clone, Copy, Debug)]
struct NextPulse {
    number: u64,
    not_before_ns: i128,
}

#[derive(Debug)]
struct LastReading {
    next_pulse: NextPulse,
    /// The end of the first reading that found this count.
    ended: HostNanos,
}

impl NextPulse {
    fn not_before(self, ns: i128) -> Self {
        Self {
            not_before_ns: self.not_before_ns.max(ns),
            ..self
        }
    }
}

impl RunningComparison {
    pub fn new(rate: FrameRate, cameras: &[CameraTiming]) -> Self {
        Self {
            period_ns: rate.period_ns().into(),
            drift_ns: rate.drift_ns().into(),
            cameras: cameras
                .iter()
                .map(|camera| Camera {
                    frame_end_ns: camera.frame_end_ns(),
                    shown: 0,
                    last_number: None,
                    last_end_ns: None,
                    is_lost: false,
                })
                .collect(),
            latest: None,
            next_pulse: None,
            unconfirmed: None,
            has_ended: false,
            has_fault: false,
            contradiction: None,
        }
    }

    pub fn reading_interval(rate: FrameRate) -> Duration {
        let period_ms = 1000.0 / rate.hz();
        let whole = (SHORTEST_READING_INTERVAL_MS / period_ms - READING_STEP).ceil();
        Duration::from_secs_f64((whole.max(0.0) + READING_STEP) * period_ms / 1000.0)
    }

    /// Number of first frames of each camera that show one pulse after the other.
    pub fn frames(&self) -> impl Iterator<Item = u64> + Clone {
        self.cameras.iter().map(|camera| camera.shown)
    }

    /// Groups from the first one in which every camera shows its own pulse.
    pub fn groups(&self) -> u64 {
        self.frames().min().unwrap_or_default()
    }

    /// Whether there were fewer pulses than groups, or a frame ended before its pulse can
    /// have caused it. Then the count, the rate or a setting of a camera is not what it
    /// seems.
    pub const fn contradiction(&self) -> Option<&Contradiction> {
        self.contradiction.as_ref()
    }

    /// The timestamps show a fault. Nothing more is proven, so a segment that the fault has
    /// refuted stays refuted.
    pub const fn stop_proving(&mut self) {
        self.has_fault = true;
    }

    /// Adds the next group, also after a fault. Frames that say nothing about their pulse are
    /// left out.
    pub fn observe(&mut self, group: u64, deliveries: &[Option<Delivery>], received: HostNanos) {
        let cameras = self.cameras.iter_mut().zip(deliveries);
        let ended_ns: Vec<_> = cameras
            .map(|(camera, &delivery)| camera.end_ns(delivery))
            .collect();
        if ended_ns.iter().any(Option::is_some) {
            self.latest = Some(Transfers {
                group,
                ended_ns,
                received,
            });
            self.compare();
        }
    }

    /// Adds a reading that took place between `began` and `ended` and found that many
    /// `pulses`.
    pub fn read(&mut self, pulses: u64, began: HostNanos, ended: HostNanos) {
        let Some(latest) = &self.latest else {
            return;
        };
        let Some(&ended_ns) = latest.ended_ns.iter().flatten().max() else {
            return;
        };
        // All transfers of the group had ended when the program had its frames.
        let since_ns = signed_ns(began, latest.received);
        let read_ns = i128::from(ended_ns) + at_least(since_ns);
        // Each of these groups needed a pulse of its own, and one camera is enough to show it.
        let cameras = latest.ended_ns.iter().zip(&self.cameras);
        let pulse_ns = cameras.filter_map(|(&ended_ns, camera)| {
            Some(latest_pulse_ns(ended_ns?, camera.frame_end_ns))
        });
        let is_counted = pulse_ns.min().is_some_and(|pulse_ns| pulse_ns <= read_ns);
        // The counter shows the first pulse late, maybe only after its frames have ended.
        if is_counted && pulses <= latest.group && latest.group > 0 {
            let group = latest.group;
            let fewer = Contradiction::FewerPulsesThanGroups { group, pulses };
            self.contradiction.get_or_insert(fewer);
        }
        if self.has_ended || pulses == 0 {
            return;
        }
        let next_pulse = NextPulse {
            number: pulses,
            not_before_ns: read_ns - COUNTER_SPREAD_NS,
        };
        match self.unconfirmed.take() {
            Some(last) if last.next_pulse.number == pulses => {
                let pause_ns = at_least(signed_ns(began, last.ended));
                if pause_ns > self.period_ns + self.drift_ns + COUNTER_SPREAD_NS {
                    self.has_ended = true;
                    return;
                }
                let not_before_ns = next_pulse.not_before_ns;
                self.unconfirmed = Some(LastReading {
                    next_pulse: last.next_pulse.not_before(not_before_ns),
                    ..last
                });
            }
            last => {
                self.unconfirmed = Some(LastReading { next_pulse, ended });
                if let Some(LastReading { next_pulse, .. }) = last {
                    // This pulse has come since, so it came after that reading.
                    let known_ns = self.not_before_ns(next_pulse.number);
                    let known_ns = known_ns.unwrap_or(next_pulse.not_before_ns);
                    self.next_pulse = Some(next_pulse.not_before(known_ns));
                    self.compare();
                }
            }
        }
    }

    fn not_before_ns(&self, pulse: u64) -> Option<i128> {
        let next = self.next_pulse?;
        let pulses = i128::from(pulse) - i128::from(next.number);
        let shift_ns = pulses * self.period_ns - pulses.abs() * self.drift_ns;
        Some(next.not_before_ns + shift_ns)
    }

    fn compare(&mut self) {
        let Some(latest) = &self.latest else {
            return;
        };
        // A frame shows the pulse of its group or, if its camera has skipped any, at least the
        // next one.
        let (Some(own_ns), Some(next_ns)) = (
            self.not_before_ns(latest.group),
            self.not_before_ns(latest.group + 1),
        ) else {
            return;
        };
        let cameras = self.cameras.iter_mut().zip(&latest.ended_ns);
        for (index, (camera, &ended_ns)) in cameras.enumerate() {
            let Some(ended_ns) = ended_ns else {
                continue;
            };
            let latest_pulse_ns = latest_pulse_ns(ended_ns, camera.frame_end_ns);
            if latest_pulse_ns < own_ns {
                let early = Contradiction::FrameBeforePulse {
                    camera: index,
                    group: latest.group,
                    early_ns: saturate(own_ns - latest_pulse_ns),
                };
                self.contradiction.get_or_insert(early);
            } else if !self.has_fault && latest_pulse_ns < next_ns {
                camera.shown = latest.group + 1;
            }
        }
    }
}

/// The latest time at which the counter showed the pulse of a frame that ended then.
fn latest_pulse_ns(ended_ns: u64, frame_end_ns: i64) -> i128 {
    i128::from(ended_ns) - i128::from(frame_end_ns) + EARLIEST_END_NS
}

#[cfg(test)]
mod tests {
    use cam_recorder_events::DeviceNanos;

    use super::*;

    #[test]
    fn a_pause_of_the_generator_ends_the_comparison_and_keeps_what_it_has_shown() {
        const MS: u64 = 1_000_000;
        let rate = FrameRate::from_hz(200.0).unwrap();
        let camera = CameraTiming::new(1000.0, 1000.0).unwrap();
        let mut comparison = RunningComparison::new(rate, &[camera]);
        let host = HostNanos;
        // Pulse 10 comes 20 ms late, and all later ones follow it regularly.
        let pulse_ns = |pulse: u64| (pulse * 5 + if pulse < 10 { 0 } else { 20 }) * MS;
        let mut shown = Vec::new();
        for group in 0..20 {
            let ended_ns = pulse_ns(group) + 2 * MS;
            let delivery = Delivery {
                number: group,
                timestamp_ns: Some(DeviceNanos(ended_ns + 1)),
            };
            comparison.observe(group, &[Some(delivery)], host(ended_ns));
            let next_ns = pulse_ns(group + 1);
            for read_ns in [ended_ns + MS, next_ns - 1000] {
                comparison.read(group + 1, host(read_ns), host(read_ns));
            }
            shown.push(comparison.groups());
        }
        assert_eq!(comparison.contradiction(), None);
        assert_eq!(shown[9..], [10; 11]);
    }
}
