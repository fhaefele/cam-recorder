use std::time::Duration;

use cam_recorder_events::HostNanos;

use crate::{CameraTiming, Contradiction, FrameRate, pairing::saturate};

/// A frame may end this much sooner than exposure and readout after the counter
/// showed its pulse. This covers the read-back values, the way of the pulse to the
/// camera and the time until the counter shows the start of a pulse.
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

/// This part of a time that the host measured from a frame to a reading is given up. It
/// covers a clock that is up to a seventh too fast or a ninth too slow. The kernel lets a
/// program that sets the clock change its rate by up to 10.05 %. So much tolerance costs
/// little, because this time is short whenever the comparison is tight.
const HOST_CLOCK_TOLERANCE: i128 = 8;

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
    /// Exposure and readout of each camera.
    frame_ends_ns: Vec<i64>,
    latest: Option<Transfers>,
    next_pulse: Option<NextPulse>,
    /// The last reading, until a later one shows that the pulses went on.
    unconfirmed: Option<LastReading>,
    /// The pulses have stopped or paused, so they are not regular any more.
    has_ended: bool,
    /// After a fault only contradictions are looked for.
    has_fault: bool,
    /// See [`frames`](Self::frames).
    shown: Vec<u64>,
    /// The first one. Nothing that is shown after it can be trusted.
    contradiction: Option<Contradiction>,
}

/// The last complete group.
#[derive(Debug)]
struct Transfers {
    group: u64,
    ended_ns: Vec<u64>,
    /// When the program had all frames.
    received: HostNanos,
}

/// A pulse that had not come yet at a time on the clock of the transfers.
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
            frame_ends_ns: cameras.iter().map(|camera| camera.frame_end_ns()).collect(),
            latest: None,
            next_pulse: None,
            unconfirmed: None,
            has_ended: false,
            has_fault: false,
            shown: vec![0; cameras.len()],
            contradiction: None,
        }
    }

    pub fn reading_interval(rate: FrameRate) -> Duration {
        let period_ms = 1000.0 / rate.hz();
        let whole = (SHORTEST_READING_INTERVAL_MS / period_ms - READING_STEP).ceil();
        Duration::from_secs_f64((whole.max(0.0) + READING_STEP) * period_ms / 1000.0)
    }

    /// Number of first frames of each camera that show one pulse after the other.
    pub fn frames(&self) -> &[u64] {
        &self.shown
    }

    /// Groups from the first one in which every camera shows its own pulse.
    pub fn groups(&self) -> u64 {
        self.shown.iter().copied().min().unwrap_or_default()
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

    /// Adds a group without a fault. `ended_ns` holds the transfer timestamps.
    pub fn observe(&mut self, group: u64, ended_ns: Vec<u64>, received: HostNanos) {
        self.latest = Some(Transfers {
            group,
            ended_ns,
            received,
        });
        self.compare();
    }

    /// Adds a reading that took place between `began` and `ended` and found that many
    /// `pulses`.
    pub fn read(&mut self, pulses: u64, began: HostNanos, ended: HostNanos) {
        let Some(latest) = &self.latest else {
            return;
        };
        let Some(&ended_ns) = latest.ended_ns.iter().max() else {
            return;
        };
        // All transfers of the group had ended when the program had its frames.
        let since_ns = signed_ns(began, latest.received);
        let read_ns = i128::from(ended_ns) + at_least(since_ns);
        // Each of these groups needed a pulse of its own.
        let cameras = latest.ended_ns.iter().zip(&self.frame_ends_ns);
        let pulse_ns = cameras.map(|(&ended, &frame_end)| latest_pulse_ns(ended, frame_end));
        let is_counted = pulse_ns.min().is_some_and(|pulse_ns| pulse_ns <= read_ns);
        if is_counted && pulses <= latest.group {
            let group = latest.group;
            let fewer = Contradiction::FewerPulsesThanGroups { group, pulses };
            self.contradiction.get_or_insert(fewer);
        }
        if self.has_ended {
            return;
        }
        let next_pulse = NextPulse {
            number: pulses,
            not_before_ns: read_ns,
        };
        match self.unconfirmed.take() {
            Some(last) if last.next_pulse.number == pulses => {
                let pause_ns = at_least(signed_ns(began, last.ended));
                if pause_ns > self.period_ns + self.drift_ns {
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
        // Frames come in the order of their pulses, so a frame shows the pulse of its
        // group or, if its camera has skipped any, at least the next one.
        let (Some(own_ns), Some(next_ns)) = (
            self.not_before_ns(latest.group),
            self.not_before_ns(latest.group + 1),
        ) else {
            return;
        };
        let cameras = latest.ended_ns.iter().zip(&self.frame_ends_ns);
        let cameras = self.shown.iter_mut().zip(cameras).enumerate();
        for (camera, (shown, (&ended_ns, &frame_end_ns))) in cameras {
            let latest_pulse_ns = latest_pulse_ns(ended_ns, frame_end_ns);
            if latest_pulse_ns < own_ns {
                let early = Contradiction::FrameBeforePulse {
                    camera,
                    group: latest.group,
                    early_ns: saturate(own_ns - latest_pulse_ns),
                };
                self.contradiction.get_or_insert(early);
            } else if !self.has_fault && latest_pulse_ns < next_ns {
                *shown = latest.group + 1;
            }
        }
    }
}

/// The latest time at which the counter showed the pulse of a frame that ended then.
fn latest_pulse_ns(ended_ns: u64, frame_end_ns: i64) -> i128 {
    i128::from(ended_ns) - i128::from(frame_end_ns) + EARLIEST_END_NS
}

/// The least time on the clock of the transfers if the host measured this one. Both
/// times and the tolerance are rounded to 1 ns.
const fn at_least(host_ns: i128) -> i128 {
    host_ns - host_ns.abs() / HOST_CLOCK_TOLERANCE - 2
}

fn signed_ns(time: HostNanos, reference: HostNanos) -> i128 {
    i128::from(time.0) - i128::from(reference.0)
}

#[cfg(test)]
mod tests {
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
            comparison.observe(group, vec![ended_ns], host(ended_ns));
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
