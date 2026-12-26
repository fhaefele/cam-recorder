use std::{collections::VecDeque, time::Duration};

use crate::{FrameRate, pairing::saturate};

const WINDOW: usize = 64;
const DRIFT_BLOCK: usize = 8;
const DRIFT_INTERVALS: usize = 31;
/// One part in this many of a period.
const DRIFT_LIMIT: f64 = 100.0;

/// Timing of one camera for the operator and the event log. It is diagnostic
/// and never decides whether a recording is valid.
#[derive(Clone, Debug, PartialEq)]
pub struct CadenceStatistics {
    pub configured_rate_hz: f64,
    /// Rate over the last 64 transfers.
    pub observed_rate_hz: Option<f64>,
    /// Rate at which the host received the last 64 frames.
    pub receive_rate_hz: Option<f64>,
    /// Rate since the transfer clock started.
    pub segment_rate_hz: Option<f64>,
    pub observed_frames: u64,
    pub frame_id_gaps: u64,
    pub nonmonotonic_timestamps: u64,
    /// Intervals longer than the capture deadline.
    pub stall_count: u64,
    pub longest_interval_ns: u64,
    pub interval_stddev_ns: f64,
    /// Elapsed time minus the time the configured rate would have taken.
    pub drift_ns: i64,
    pub drift_ppm: f64,
    /// The typical period is more than 1 % off. Single delays do not count.
    pub sustained_drift: bool,
}

/// Collects the cadence of one camera in bounded memory.
#[derive(Debug)]
pub struct CameraCadence {
    rate: FrameRate,
    deadline_ns: u128,
    frames: u64,
    gaps: u64,
    nonmonotonic: u64,
    stalls: u64,
    last_number: Option<u64>,
    transfers: TransferClock,
    received_ns: VecDeque<u64>,
}

impl CameraCadence {
    /// `deadline` is the result of [`capture_deadline`](crate::capture_deadline).
    pub fn new(rate: FrameRate, deadline: Duration) -> Self {
        Self {
            rate,
            deadline_ns: deadline.as_nanos(),
            frames: 0,
            gaps: 0,
            nonmonotonic: 0,
            stalls: 0,
            last_number: None,
            transfers: TransferClock::default(),
            received_ns: VecDeque::with_capacity(WINDOW),
        }
    }

    /// Forgets the clocks and keeps the totals. Call it when pulses start
    /// again, so that the pause does not count as an interval.
    pub fn restart(&mut self) {
        self.last_number = None;
        self.transfers = TransferClock::default();
        self.received_ns.clear();
    }

    /// Adds the next frame. `transferred_ns` is the end of its transfer on the
    /// clock of the frame grabber, where 0 means that there is none.
    /// `received_ns` is the time of receipt on the monotonic clock of the host.
    pub fn observe(&mut self, number: u64, transferred_ns: Option<u64>, received_ns: u64) {
        self.frames += 1;
        match self.last_number.replace(number) {
            Some(last) if number <= last => self.transfers = TransferClock::default(),
            Some(last) => self.gaps = self.gaps.saturating_add(number - last - 1),
            None => {}
        }
        if let Some(transferred_ns) = transferred_ns.filter(|&ns| ns > 0) {
            self.observe_transfer(number, transferred_ns);
        }
        if self.received_ns.back().is_some_and(|&l| received_ns <= l) {
            self.received_ns.clear();
        }
        push(&mut self.received_ns, received_ns);
    }

    fn observe_transfer(&mut self, number: u64, transferred_ns: u64) {
        if let Some((last_number, last_ns)) = self.transfers.last {
            if transferred_ns <= last_ns {
                self.nonmonotonic += 1;
                self.transfers = TransferClock::default();
            } else {
                let interval_ns = transferred_ns - last_ns;
                self.stalls += u64::from(u128::from(interval_ns) > self.deadline_ns);
                self.transfers
                    .add_interval(interval_ns, number - last_number);
            }
        }
        self.transfers.first_ns.get_or_insert(transferred_ns);
        self.transfers.last = Some((number, transferred_ns));
        push(&mut self.transfers.recent_ns, transferred_ns);
    }

    pub fn statistics(&self) -> CadenceStatistics {
        let clock = &self.transfers;
        let elapsed_ns = clock
            .last
            .zip(clock.first_ns)
            .map_or(0, |((_, last), first)| last - first);
        let nominal_ns = clock.pulses as f64 * 1e9 / self.rate.hz();
        let drift_ns = i128::from(elapsed_ns) - nominal_ns.round() as i128;
        CadenceStatistics {
            configured_rate_hz: self.rate.hz(),
            observed_rate_hz: window_rate_hz(&clock.recent_ns),
            receive_rate_hz: window_rate_hz(&self.received_ns),
            segment_rate_hz: (elapsed_ns > 0)
                .then(|| clock.intervals as f64 * 1e9 / elapsed_ns as f64),
            observed_frames: self.frames,
            frame_id_gaps: self.gaps,
            nonmonotonic_timestamps: self.nonmonotonic,
            stall_count: self.stalls,
            longest_interval_ns: clock.longest_ns,
            interval_stddev_ns: clock.stddev_ns(),
            drift_ns: saturate(drift_ns),
            drift_ppm: if nominal_ns > 0.0 {
                drift_ns as f64 * 1e6 / nominal_ns
            } else {
                0.0
            },
            sustained_drift: clock.has_sustained_drift(self.rate),
        }
    }
}

/// Everything that is meaningless once the transfer clock starts again.
#[derive(Debug, Default)]
struct TransferClock {
    first_ns: Option<u64>,
    /// Number and transfer time of the last frame that has one.
    last: Option<(u64, u64)>,
    recent_ns: VecDeque<u64>,
    recent_periods_ns: VecDeque<f64>,
    intervals: u64,
    /// Pulses covered by the intervals, including those of frames that the driver
    /// lost or did not time.
    pulses: u64,
    longest_ns: u64,
    mean_ns: f64,
    squared_deviations: f64,
}

impl TransferClock {
    fn add_interval(&mut self, interval_ns: u64, pulses: u64) {
        let interval = interval_ns as f64;
        self.intervals += 1;
        self.pulses = self.pulses.saturating_add(pulses);
        self.longest_ns = self.longest_ns.max(interval_ns);
        push(&mut self.recent_periods_ns, interval / pulses as f64);
        // Welford's method keeps the deviation of a long session in one number.
        let deviation = interval - self.mean_ns;
        self.mean_ns += deviation / self.intervals as f64;
        self.squared_deviations += deviation * (interval - self.mean_ns);
    }

    fn stddev_ns(&self) -> f64 {
        if self.intervals == 0 {
            return 0.0;
        }
        (self.squared_deviations / self.intervals as f64)
            .max(0.0)
            .sqrt()
    }

    /// Jitter cancels within the mean of a block, and the median of the blocks
    /// ignores single stalls.
    fn has_sustained_drift(&self, rate: FrameRate) -> bool {
        let periods = &self.recent_periods_ns;
        if periods.len() < DRIFT_INTERVALS {
            return false;
        }
        let recent: Vec<f64> = periods
            .iter()
            .skip(periods.len() % DRIFT_BLOCK)
            .copied()
            .collect();
        let mut means: Vec<f64> = recent
            .as_chunks::<DRIFT_BLOCK>()
            .0
            .iter()
            .map(|block| block.iter().sum::<f64>() / DRIFT_BLOCK as f64)
            .collect();
        means.sort_by(f64::total_cmp);
        let middle = means.len() / 2;
        let median = if means.len().is_multiple_of(2) {
            f64::midpoint(means[middle - 1], means[middle])
        } else {
            means[middle]
        };
        let period = 1e9 / rate.hz();
        // Exact for whole periods, as neither side is divided.
        (median - period).abs() * DRIFT_LIMIT > period
    }
}

fn push<T>(window: &mut VecDeque<T>, value: T) {
    if window.len() == WINDOW {
        window.pop_front();
    }
    window.push_back(value);
}

fn window_rate_hz(times_ns: &VecDeque<u64>) -> Option<f64> {
    let elapsed_ns = times_ns.back()?.checked_sub(*times_ns.front()?)?;
    (elapsed_ns > 0).then(|| (times_ns.len() - 1) as f64 * 1e9 / elapsed_ns as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERIOD_NS: u64 = 5_000_000;

    fn cadence() -> CameraCadence {
        let rate = FrameRate::from_hz(200.0).unwrap();
        CameraCadence::new(rate, Duration::from_millis(43))
    }

    /// Feeds consecutive frames with these transfer intervals.
    fn feed(cadence: &mut CameraCadence, start_ns: u64, intervals_ns: &[u64]) -> u64 {
        let mut time = start_ns;
        let first = cadence.last_number.map_or(1, |number| number + 1);
        cadence.observe(first, Some(time), time + 700);
        for (number, interval) in (first + 1..).zip(intervals_ns) {
            time += interval;
            cadence.observe(number, Some(time), time + 700);
        }
        time
    }

    #[test]
    fn a_steady_camera_has_the_configured_rate_and_no_drift() {
        let mut cadence = cadence();
        feed(&mut cadence, 9_000, &[PERIOD_NS; 200]);
        let statistics = cadence.statistics();
        assert_eq!(statistics.observed_frames, 201);
        assert_eq!(statistics.observed_rate_hz, Some(200.0));
        assert_eq!(statistics.receive_rate_hz, Some(200.0));
        assert_eq!(statistics.segment_rate_hz, Some(200.0));
        assert_eq!(statistics.interval_stddev_ns, 0.0);
        assert_eq!((statistics.drift_ns, statistics.drift_ppm), (0, 0.0));
        assert_eq!((statistics.stall_count, statistics.frame_id_gaps), (0, 0));
        assert!(!statistics.sustained_drift);
    }

    #[test]
    fn drift_must_exceed_one_percent_over_enough_intervals() {
        for (interval_ns, count, expected) in [
            (PERIOD_NS + 40_000, 64, false),
            (PERIOD_NS + 50_000, 64, false),
            (PERIOD_NS + 50_001, 64, true),
            (PERIOD_NS - 50_000, 64, false),
            (PERIOD_NS - 50_001, 64, true),
            (PERIOD_NS + 60_000, 64, true),
            (PERIOD_NS - 60_000, 64, true),
            (PERIOD_NS + 60_000, 30, false),
            (PERIOD_NS + 60_000, 31, true),
        ] {
            let mut cadence = cadence();
            feed(&mut cadence, 1, &vec![interval_ns; count]);
            let drift = cadence.statistics().sustained_drift;
            assert_eq!(drift, expected, "{count} x {interval_ns}");
        }
    }

    #[test]
    fn a_single_stall_is_counted_without_becoming_drift() {
        let mut cadence = cadence();
        let mut intervals = [PERIOD_NS; 63];
        intervals[20] = 43_000_001;
        feed(&mut cadence, 1, &intervals);
        let statistics = cadence.statistics();
        assert_eq!(statistics.stall_count, 1);
        assert_eq!(statistics.longest_interval_ns, 43_000_001);
        assert_eq!(statistics.drift_ns, 38_000_001);
        assert!(!statistics.sustained_drift);
    }

    #[test]
    fn frames_lost_by_the_driver_are_gaps_and_not_drift() {
        let mut cadence = cadence();
        cadence.observe(4, Some(1_000), 1_100);
        cadence.observe(7, Some(1_000 + 3 * PERIOD_NS), 1_100 + 3 * PERIOD_NS);
        let statistics = cadence.statistics();
        assert_eq!(statistics.frame_id_gaps, 2);
        assert_eq!(statistics.drift_ns, 0);
    }

    #[test]
    fn frames_without_a_transfer_time_do_not_look_like_a_stall() {
        let mut cadence = cadence();
        for (number, transferred_ns) in [
            (1, Some(0)),
            (2, Some(7_005_000_000)),
            (3, None),
            (4, Some(7_005_000_000 + 2 * PERIOD_NS)),
        ] {
            cadence.observe(number, transferred_ns, number * PERIOD_NS);
        }
        let statistics = cadence.statistics();
        assert_eq!(statistics.observed_frames, 4);
        assert_eq!(statistics.longest_interval_ns, 2 * PERIOD_NS);
        assert_eq!((statistics.stall_count, statistics.drift_ns), (0, 0));
        assert_eq!(statistics.receive_rate_hz, Some(200.0));
    }

    #[test]
    fn totals_beyond_their_range_stay_at_its_end() {
        let mut cadence = cadence();
        cadence.observe(0, None, 1);
        cadence.observe(u64::MAX, None, 2);
        cadence.restart();
        cadence.observe(0, None, 3);
        cadence.observe(3, None, 4);
        assert_eq!(cadence.statistics().frame_id_gaps, u64::MAX);

        for (number, transferred_ns, drift_ns) in
            [(2_000_000_000_000, 2, i64::MIN), (1, u64::MAX, i64::MAX)]
        {
            let mut cadence = self::cadence();
            cadence.observe(0, Some(1), 1);
            cadence.observe(number, Some(transferred_ns), 2);
            let statistics = cadence.statistics();
            assert_eq!(statistics.drift_ns, drift_ns);
            assert_eq!(statistics.drift_ppm < 0.0, drift_ns < 0);
        }
    }

    #[test]
    fn a_clock_that_goes_back_starts_a_new_window_and_keeps_totals() {
        let mut cadence = cadence();
        feed(&mut cadence, 900_000_000, &[PERIOD_NS, 50_000_000]);
        feed(&mut cadence, 5_000, &[PERIOD_NS; 2]);
        let statistics = cadence.statistics();
        assert_eq!(statistics.observed_frames, 6);
        assert_eq!(statistics.nonmonotonic_timestamps, 1);
        assert_eq!(statistics.stall_count, 1);
        assert_eq!(statistics.longest_interval_ns, PERIOD_NS);
        assert_eq!(statistics.drift_ns, 0);
    }

    #[test]
    fn a_pause_between_two_runs_is_not_an_interval() {
        let mut cadence = cadence();
        let end = feed(&mut cadence, 1, &[PERIOD_NS; 3]);
        cadence.restart();
        assert_eq!(cadence.statistics().observed_rate_hz, None);
        cadence.observe(1, Some(end + 9_000_000_000), end + 9_000_000_000);
        let statistics = cadence.statistics();
        assert_eq!(statistics.observed_frames, 5);
        assert_eq!(
            (statistics.stall_count, statistics.longest_interval_ns),
            (0, 0)
        );
    }
}
