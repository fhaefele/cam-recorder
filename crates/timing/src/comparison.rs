use std::{collections::VecDeque, time::Duration};

use cam_recorder_events::HostNanos;

use crate::{
    CameraTiming, Contradiction, Delivery, FrameRate, PulseCountError,
    pace::{AlreadyShown, compare_exactly},
    pairing::saturate,
    tolerances::{COUNTER_SPREAD_NS, HOST_CLOCK_TOLERANCE, at_least, signed_ns},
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

/// So many groups wait for a reading, and so many readings for a group. Normally it is a few.
const MOST_WAITING: usize = 1024;

/// Shows while pulses run that no camera has skipped one.
///
/// See [`PulseRun`](crate::PulseRun#comparison-while-pulses-run) for the reasoning.
#[derive(Debug)]
pub(crate) struct RunningComparison {
    rate: FrameRate,
    cameras: Vec<Camera>,
    /// Groups since the last confirmed reading, those still needed by a rising
    /// count, and always the last one. Only frames that say something about a pulse.
    groups: VecDeque<Transfers>,
    /// A retired transfer may still place a later reading on the shared clock.
    retired: Option<GroupTimes>,
    readings: EarlierReadings,
    next_pulse: Option<NextPulse>,
    /// From the last reading, until a later one shows that the pulses went on.
    unconfirmed: Option<NextPulse>,
    shown: Option<AlreadyShown>,
    /// The pulses have stopped or paused, so they are not regular any more.
    has_ended: bool,
    /// After a fault only contradictions are looked for.
    has_fault: bool,
    /// Once the counter is lost, the generator may have started again.
    counter_lost: bool,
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

#[derive(Debug)]
struct Transfers {
    times: GroupTimes,
    /// One entry per camera, see [`Camera::end_ns`].
    ended_ns: Vec<Option<u64>>,
}

/// Ties the clock of the transfers to that of the host.
#[derive(Clone, Copy, Debug)]
struct GroupTimes {
    group: u64,
    /// The latest end of a transfer.
    ended_ns: i128,
    /// When the counter had shown the pulse of the group at the latest. One camera is enough to
    /// know it.
    shown_ns: i128,
    /// When the program had all frames, so all transfers had ended.
    received: HostNanos,
}

impl GroupTimes {
    /// The earliest time on the clock of the transfers.
    fn at_least_ns(&self, time: HostNanos) -> i128 {
        self.ended_ns + at_least(signed_ns(time, self.received))
    }

    /// For readings after receipt, every transfer advances the lower bound by
    /// 7/8 of the elapsed host time. Keep the highest bound before rounding.
    /// Always evaluate the signed interval in `at_least_ns`, even if a reading
    /// began before this receipt.
    fn keep_for_later(self, retired: &mut Option<Self>) {
        let offset = |times: Self| {
            let tolerance = HOST_CLOCK_TOLERANCE;
            tolerance * times.ended_ns - (tolerance - 1) * i128::from(times.received.0)
        };
        if self.received.0 != u64::MAX && retired.is_none_or(|old| offset(self) > offset(old)) {
            *retired = Some(self);
        }
    }

    fn received_since(&self, time: HostNanos) -> bool {
        // The latest possible receipt stands for an unknown time and may be followed
        // by an earlier one.
        self.received.0 != u64::MAX && self.received >= time
    }
}

/// A reading that groups passed on later may contradict.
#[derive(Clone, Copy, Debug)]
struct EarlierReading {
    pulses: u64,
    began: HostNanos,
    /// Earliest time on the shared transfer clock, if any group has placed the reading on it.
    not_before_ns: Option<i128>,
    /// The earliest pulse this count missed. Keep it until both the receipts catch
    /// up and the count rises, because a repeated count can still refute its group.
    pending: Option<MissingPulse>,
}

/// A reading that did not count the pulse of a group. A later transfer can still show
/// that the reading came after the pulse, even when the group itself arrived late.
#[derive(Clone, Copy, Debug)]
struct MissingPulse {
    group: u64,
    shown_ns: i128,
    pulses: u64,
    began: HostNanos,
}

impl MissingPulse {
    /// With a receipt after the reading, each ns since the reading costs up to 9/8 ns
    /// on the transfer clock. The smallest difference is therefore the easiest to refute
    /// for every later receipt. Compare before rounding, and check the actual times below.
    fn keep(self, strongest: &mut Option<Self>) {
        let difference = |pulse: Self| {
            let tolerance = HOST_CLOCK_TOLERANCE;
            tolerance * pulse.shown_ns - (tolerance + 1) * i128::from(pulse.began.0)
        };
        if strongest.is_none_or(|old| difference(self) < difference(old)) {
            *strongest = Some(self);
        }
    }

    fn contradiction(self) -> Contradiction {
        Contradiction::FewerPulsesThanGroups {
            group: self.group,
            pulses: self.pulses,
        }
    }
}

impl EarlierReading {
    fn contradiction(&self) -> Option<Contradiction> {
        let pulse = self.pending?;
        (pulse.shown_ns <= self.not_before_ns?).then(|| pulse.contradiction())
    }

    fn compare(&mut self, times: GroupTimes) -> Option<Contradiction> {
        // The counter shows the first pulse late, maybe only after its frames have ended.
        if times.group == 0 || self.pulses > times.group {
            return None;
        }
        let missing = MissingPulse {
            group: times.group,
            shown_ns: times.shown_ns,
            pulses: self.pulses,
            began: self.began,
        };
        if self
            .pending
            .is_none_or(|old| missing.shown_ns < old.shown_ns)
        {
            self.pending = Some(missing);
        }
        self.contradiction()
    }
}

#[derive(Debug, Default)]
struct EarlierReadings {
    waiting: VecDeque<EarlierReading>,
    strongest: Option<MissingPulse>,
}

impl EarlierReadings {
    /// Fails if there is no room. Without this reading a contradiction could be missed.
    fn add(
        &mut self,
        mut reading: EarlierReading,
        groups: &VecDeque<Transfers>,
    ) -> Result<Option<Contradiction>, PulseCountError> {
        // The counter was sampled in order. Even if the latest group arrived late, neither
        // lower bound can weaken when a reading replaces one with the same or a lower count.
        if let Some(last) = self.waiting.back() {
            reading.began = reading.began.max(last.began);
            reading.not_before_ns = reading.not_before_ns.max(last.not_before_ns);
        }
        if let Some(last) = self
            .waiting
            .pop_back_if(|before| before.pulses == reading.pulses)
        {
            reading.pending = last.pending.map(|pulse| MissingPulse {
                began: reading.began,
                ..pulse
            });
        }
        if self.waiting.len() == MOST_WAITING {
            return Err(PulseCountError::GroupsTooFarBehind {
                readings: MOST_WAITING,
            });
        }
        // A repeated count can place the reading after a pulse whose group has
        // already left the queue of transfers.
        let found = reading.contradiction().or_else(|| {
            groups
                .iter()
                .rev()
                .find_map(|group| reading.compare(group.times))
        });
        self.waiting.push_back(reading);
        Ok(found)
    }

    /// Keep the last reading that did not count this group's pulse, even when the
    /// group has no timestamps. An older one only waits for receipts to catch up.
    fn advance(&mut self, group: u64) {
        let missed = self
            .waiting
            .partition_point(|reading| reading.pulses <= group);
        if missed > 1 {
            let pulses = self.waiting[missed - 1].pulses;
            self.waiting
                .retain(|r| r.pulses >= pulses || r.pending.is_some());
        }
    }

    fn observe(&mut self, times: GroupTimes) -> Option<Contradiction> {
        // A queued group can place the reading more precisely than the groups before it.
        // Normally only a few readings still wait for their groups.
        let newest = self.waiting.back()?.pulses;
        let mut latest = None;
        for reading in &mut self.waiting {
            let earliest = times.at_least_ns(reading.began);
            reading.not_before_ns = reading.not_before_ns.max(Some(earliest));
            if let Some(found) = reading.contradiction() {
                return Some(found);
            }
            // Before the reading the tolerance uses 7/8. Only merge candidates
            // once receipts have caught up and a repeat of this count is impossible.
            if reading.pulses < newest
                && times.received_since(reading.began)
                && let Some(pulse) = reading.pending.take()
            {
                pulse.keep(&mut self.strongest);
            }
            if reading.pulses <= times.group {
                latest = Some(reading);
            }
        }
        if let Some(missing) = self.strongest
            && missing.shown_ns <= times.at_least_ns(missing.began)
        {
            return Some(missing.contradiction());
        }
        latest?.compare(times)
    }

    /// Whether the last reading counted at least the pulse this group needs.
    fn counted(&self, group: u64) -> bool {
        self.waiting
            .back()
            .is_some_and(|reading| group < reading.pulses)
    }
}

/// The earliest time on the clock of the transfers at which the counter can have shown a
/// pulse. It also holds for all others if whole periods are added, because it leaves room for
/// one that the counter shows sooner than this one.
#[derive(Clone, Copy, Debug)]
struct NextPulse {
    number: u64,
    not_before_ns: i128,
    /// The last group before the reading that has shown this.
    after_group: u64,
}

impl NextPulse {
    fn not_before(self, ns: i128) -> Self {
        Self {
            not_before_ns: self.not_before_ns.max(ns),
            ..self
        }
    }

    /// The one of both after which later pulses come later. `later` is from a later reading.
    fn stricter(self, rate: FrameRate, later: Self) -> Self {
        let elapsed = compare_exactly(
            later.not_before_ns - self.not_before_ns,
            (1, 1),
            later.number - self.number,
            rate.shortest_period_ns(),
        );
        if elapsed.is_ge() { later } else { self }
    }
}

impl RunningComparison {
    pub fn new(rate: FrameRate, cameras: &[CameraTiming]) -> Self {
        Self {
            rate,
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
            groups: VecDeque::new(),
            retired: None,
            readings: EarlierReadings::default(),
            next_pulse: None,
            unconfirmed: None,
            shown: None,
            has_ended: false,
            has_fault: false,
            counter_lost: false,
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

    /// No more readings can be used, but a delayed group can still contradict an earlier one.
    pub const fn end(&mut self) {
        self.counter_lost = true;
    }

    /// Adds the next group, also after a fault. Frames that say nothing about their pulse are
    /// left out.
    pub fn observe(&mut self, group: u64, deliveries: &[Option<Delivery>], received: HostNanos) {
        let cameras = self.cameras.iter_mut().zip(deliveries);
        let ended_ns: Vec<_> = cameras
            .map(|(camera, &delivery)| camera.end_ns(delivery))
            .collect();
        let Some(&last_end_ns) = ended_ns.iter().flatten().max() else {
            self.readings.advance(group);
            return;
        };
        let pulses = ended_ns.iter().zip(&self.cameras);
        let pulses = pulses.filter_map(|(&ended_ns, camera)| {
            Some(latest_pulse_ns(ended_ns?, camera.frame_end_ns))
        });
        let times = GroupTimes {
            group,
            ended_ns: last_end_ns.into(),
            shown_ns: pulses.min().unwrap_or(i128::MAX),
            received,
        };
        let fewer = self.readings.observe(times);
        self.readings.advance(group);
        // Even after a restart the old count had to include pulses already shown at the
        // time of the reading. Only the pulses it actually counted still follow the old rate.
        if self.counter_lost && !self.readings.counted(group) {
            self.contradict(fewer);
            return;
        }
        self.groups.push_back(Transfers { times, ended_ns });
        if self.groups.len() > MOST_WAITING
            && let Some(left_out) = self.groups.pop_front()
        {
            left_out.times.keep_for_later(&mut self.retired);
            // A reading counts only if all groups after it are compared with it.
            self.unconfirmed
                .take_if(|reading| left_out.times.group > reading.after_group);
        }
        // If a frame came too early, that says more than the count.
        self.compare(self.groups.len() - 1);
        self.contradict(fewer);
    }

    /// Adds a reading that took place between `began` and `ended` and found that many
    /// `pulses`. Fails if it cannot be compared with the groups that are still missing. Then
    /// the comparison has to [end](Self::end).
    pub fn read(
        &mut self,
        pulses: u64,
        began: HostNanos,
        ended: HostNanos,
    ) -> Result<(), PulseCountError> {
        // A slow delivery weakens the bound from that group alone. Keep what earlier
        // transfers say about this reading too, without assuming that pulses continued.
        let times = self
            .groups
            .iter()
            .map(|group| group.times)
            .chain(self.retired)
            .map(|times| times.at_least_ns(began));
        let reading = EarlierReading {
            pulses,
            began,
            not_before_ns: times.max(),
            pending: None,
        };
        let fewer = self.readings.add(reading, &self.groups)?;
        self.contradict(fewer);
        self.has_ended |= self
            .shown
            .is_some_and(|shown| shown.needs_more_than(pulses, self.rate, began));
        // After a stop anything can be read, so this does not confirm the reading before either.
        if self.has_ended {
            return Ok(());
        }
        let shown = AlreadyShown::new(pulses, ended);
        self.shown = match (self.shown, shown) {
            (Some(before), Some(shown)) => Some(before.stricter(self.rate, shown)),
            (before, shown) => before.or(shown),
        };
        let Some(latest) = self.groups.back().filter(|_| pulses > 0) else {
            return Ok(());
        };
        let next_pulse = NextPulse {
            number: pulses,
            not_before_ns: latest.times.at_least_ns(began) - COUNTER_SPREAD_NS,
            after_group: latest.times.group,
        };
        match self.unconfirmed.replace(next_pulse) {
            Some(last) if last.number == pulses => {
                self.unconfirmed = Some(last.not_before(next_pulse.not_before_ns));
            }
            Some(last) => {
                // This pulse has come since, so it came after that reading.
                self.next_pulse = Some(match self.next_pulse {
                    Some(known) => known.stricter(self.rate, last),
                    None => last,
                });
                self.compare(0);
                // A repeat needs only the earliest missing pulse, already
                // kept with the reading. A rise can count that pulse but
                // still miss any later one. Keep those groups for it.
                // Only receipts before this reading can already be ranked
                // together at 7/8. Keep overlapping ones until the lower
                // time bound catches up. Unknown receipts never set a bound.
                let is_done = |group: &mut Transfers| {
                    group.times.group < last.after_group
                        && group.times.group <= pulses
                        && !group.times.received_since(began)
                };
                while let Some(group) = self.groups.pop_front_if(is_done) {
                    group.times.keep_for_later(&mut self.retired);
                }
            }
            None => {}
        }
        Ok(())
    }

    fn contradict(&mut self, found: Option<Contradiction>) {
        self.contradiction = self.contradiction.take().or(found);
    }

    fn not_before_ns(&self, pulse: u64) -> Option<i128> {
        let next = self.next_pulse?;
        let shift_ns = if pulse < next.number {
            -self.rate.most_ns(next.number - pulse)
        } else {
            self.rate.least_ns(pulse - next.number)
        };
        Some(next.not_before_ns + shift_ns)
    }

    /// Compares the groups from this position on with the pulses.
    fn compare(&mut self, first: usize) {
        for transfers in self.groups.range(first..) {
            let group = transfers.times.group;
            // A frame shows the pulse of its group or, if its camera has skipped any, at least
            // the next one.
            let Some(next_ns) = self.not_before_ns(group + 1) else {
                return;
            };
            // Nothing is known about the time at which the counter shows the first pulse.
            let own_ns = self.not_before_ns(group).filter(|_| group > 0);
            let cameras = self.cameras.iter_mut().zip(&transfers.ended_ns);
            for (index, (camera, &ended_ns)) in cameras.enumerate() {
                let Some(ended_ns) = ended_ns else {
                    continue;
                };
                let latest_pulse_ns = latest_pulse_ns(ended_ns, camera.frame_end_ns);
                if let Some(own_ns) = own_ns.filter(|&own_ns| latest_pulse_ns < own_ns) {
                    let early = Contradiction::FrameBeforePulse {
                        camera: index,
                        group,
                        early_ns: saturate(own_ns - latest_pulse_ns),
                    };
                    self.contradiction.get_or_insert(early);
                } else if !self.has_fault && !self.counter_lost && latest_pulse_ns < next_ns {
                    camera.shown = camera.shown.max(group + 1);
                }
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
                let read = comparison.read(group + 1, host(read_ns), host(read_ns));
                assert_eq!(read, Ok(()));
            }
            shown.push(comparison.groups());
        }
        assert_eq!(comparison.contradiction(), None);
        assert_eq!(shown[9..], [10; 11]);
    }
}
