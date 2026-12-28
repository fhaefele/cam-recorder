use std::{collections::VecDeque, time::Duration};

use cam_recorder_events::{DeviceNanos, FrameTiming, HostNanos};

use crate::{FrameRate, pairing::saturate, tolerances::at_least};

const WINDOW: usize = 64;
const DRIFT_BLOCK: usize = 8;
const DRIFT_INTERVALS: usize = 31;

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
    /// Intervals longer than the [capture deadline](crate::capture_deadline), which is
    /// 122 ms at 200 Hz with 4 ms exposure.
    pub stall_count: u64,
    pub longest_interval_ns: u64,
    pub interval_stddev_ns: f64,
    /// Elapsed time minus the time the configured rate would have taken.
    pub drift_ns: i64,
    pub drift_ppm: f64,
    /// The typical period is more than 1 % too long, or more than 1 % too short. Single
    /// delays do not count.
    pub sustained_drift: bool,
}

impl CadenceStatistics {
    /// As events and recordings have it. `clock_source` names the clock of the transfers.
    pub fn to_frame_timing(&self, clock_source: &str) -> FrameTiming {
        FrameTiming {
            configured_rate_hz: Some(self.configured_rate_hz),
            observed_rate_hz: self.observed_rate_hz,
            receive_rate_hz: self.receive_rate_hz,
            clock_source: clock_source.into(),
            observed_frames: self.observed_frames,
            frame_id_gaps: self.frame_id_gaps,
            nonmonotonic_timestamps: self.nonmonotonic_timestamps,
            longest_interval_ns: self.longest_interval_ns,
            drift_ns: self.drift_ns,
            segment_rate_hz: self.segment_rate_hz,
            interval_stddev_ns: Some(self.interval_stddev_ns),
            stall_count: self.stall_count,
            drift_ppm: Some(self.drift_ppm),
            sustained_drift: self.sustained_drift,
        }
    }
}

/// The clock with which the frame grabber stamps the end of a transfer, as events and
/// recordings name it.
pub const TRANSFER_CLOCK: &str = "sdk-dma-transfer";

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

    /// Adds the next frame. `transferred` is the end of its transfer, where 0 means that
    /// there is none. `received` is the time when the driver gave the frame.
    pub fn observe(
        &mut self,
        number: u64,
        transferred: Option<DeviceNanos>,
        HostNanos(received_ns): HostNanos,
    ) {
        self.frames += 1;
        match self.last_number.replace(number) {
            Some(last) if number <= last => self.transfers = TransferClock::default(),
            Some(last) => self.gaps = self.gaps.saturating_add(number - last - 1),
            None => {}
        }
        if let Some(DeviceNanos(transferred_ns)) = transferred.filter(|&DeviceNanos(ns)| ns > 0) {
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

    /// A lower bound on recent growth in the delay between transfer and receipt.
    /// This is advice for the operator. A delay alone proves no image loss.
    ///
    /// The two clocks have different origins. Compare elapsed times, allowing
    /// for the host clock to run fast. Require growth of at least a quarter
    /// period in each of three blocks, so a single pause cannot trigger this.
    pub fn receipt_lag_growth(&self) -> Option<Duration> {
        const BLOCKS: usize = 3;
        const INTERVALS: usize = 8;
        let board = &self.transfers;
        if board.last?.0 != self.last_number? {
            return None;
        }
        let mut growth = 0;
        for block in 0..BLOCKS {
            let elapsed = |times: &VecDeque<u64>| {
                let end = times.len().checked_sub(1 + block * INTERVALS)?;
                let start = end.checked_sub(INTERVALS)?;
                (times[start] != 0).then(|| i128::from(times[end] - times[start]))
            };
            let extra = at_least(elapsed(&self.received_ns)?) - elapsed(&board.recent_ns)?;
            if 4 * extra < i128::from(self.rate.period_ns()) {
                return None;
            }
            growth += extra;
        }
        // Both histories restart when their clock goes backwards. A missing
        // frame or timestamp would put different frames at the block ends.
        let mut intervals = board.recent_intervals.iter().rev().take(BLOCKS * INTERVALS);
        if intervals.any(|&(_, frames)| frames != 1) {
            return None;
        }
        Some(Duration::from_nanos(u64::try_from(growth).ok()?))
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
    /// The last intervals and the pulses that they cover.
    recent_intervals: VecDeque<(u64, u64)>,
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
        push(&mut self.recent_intervals, (interval_ns, pulses));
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

    /// Jitter cancels within a block, and single stalls spoil less than half of them.
    fn has_sustained_drift(&self, rate: FrameRate) -> bool {
        let intervals = &self.recent_intervals;
        if intervals.len() < DRIFT_INTERVALS {
            return false;
        }
        let recent = intervals.iter().skip(intervals.len() % DRIFT_BLOCK);
        let recent: Vec<(u64, u64)> = recent.copied().collect();
        let blocks = recent.as_chunks::<DRIFT_BLOCK>().0;
        let most = |is_off: fn(f64, f64) -> bool| {
            let off = blocks.iter().filter(|block| {
                let sum = |part: fn(&(u64, u64)) -> u64| -> u128 {
                    block
                        .iter()
                        .map(|interval| u128::from(part(interval)))
                        .sum()
                };
                // Compared without a division. The limits are whole numbers, so the
                // rounded product exceeds one only if the exact product does.
                let periods_e9 = sum(|&(interval_ns, _)| interval_ns) as f64 * rate.hz();
                is_off(periods_e9, sum(|&(_, pulses)| pulses) as f64)
            });
            2 * off.count() > blocks.len()
        };
        most(|periods_e9, pulses| periods_e9 > 1.01e9 * pulses)
            || most(|periods_e9, pulses| periods_e9 < 0.99e9 * pulses)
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
    use crate::{CameraTiming, capture_deadline};

    const PERIOD_NS: u64 = 5_000_000;
    const DEADLINE_NS: u64 = 122_000_000;

    fn cadence() -> CameraCadence {
        let rate = FrameRate::from_hz(200.0).unwrap();
        let camera = CameraTiming::new(4000.0, 4680.0).unwrap();
        let deadline = capture_deadline(rate, &[camera]);
        CameraCadence::new(rate, deadline)
    }

    fn observe(cadence: &mut CameraCadence, number: u64, transferred: Option<u64>, received: u64) {
        cadence.observe(number, transferred.map(DeviceNanos), HostNanos(received));
    }

    /// Feeds consecutive frames with these transfer intervals.
    fn feed(cadence: &mut CameraCadence, start_ns: u64, intervals_ns: &[u64]) -> u64 {
        let mut time = start_ns;
        let first = cadence.last_number.map_or(1, |number| number + 1);
        observe(cadence, first, Some(time), time + 700);
        for (number, interval) in (first + 1..).zip(intervals_ns) {
            time += interval;
            observe(cadence, number, Some(time), time + 700);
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
        intervals[20] = DEADLINE_NS + 1;
        feed(&mut cadence, 1, &intervals);
        let statistics = cadence.statistics();
        assert_eq!(statistics.stall_count, 1);
        assert_eq!(statistics.longest_interval_ns, DEADLINE_NS + 1);
        assert_eq!(statistics.drift_ns, (DEADLINE_NS + 1 - PERIOD_NS) as i64);
        assert!(!statistics.sustained_drift);
    }

    #[test]
    fn frames_lost_by_the_driver_are_gaps_and_not_drift() {
        let mut cadence = cadence();
        observe(&mut cadence, 4, Some(1_000), 1_100);
        observe(
            &mut cadence,
            7,
            Some(1_000 + 3 * PERIOD_NS),
            1_100 + 3 * PERIOD_NS,
        );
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
            observe(&mut cadence, number, transferred_ns, number * PERIOD_NS);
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
        observe(&mut cadence, 0, None, 1);
        observe(&mut cadence, u64::MAX, None, 2);
        cadence.restart();
        observe(&mut cadence, 0, None, 3);
        observe(&mut cadence, 3, None, 4);
        assert_eq!(cadence.statistics().frame_id_gaps, u64::MAX);

        for (number, transferred_ns, drift_ns) in
            [(2_000_000_000_000, 2, i64::MIN), (1, u64::MAX, i64::MAX)]
        {
            let mut cadence = self::cadence();
            observe(&mut cadence, 0, Some(1), 1);
            observe(&mut cadence, number, Some(transferred_ns), 2);
            let statistics = cadence.statistics();
            assert_eq!(statistics.drift_ns, drift_ns);
            assert_eq!(statistics.drift_ppm < 0.0, drift_ns < 0);
        }
    }

    #[test]
    fn exactly_one_percent_is_no_drift_at_any_rate() {
        for (hz, interval_ns, over, under) in [
            (300.0, 3_300_000, 3_300_001, 3_299_999),
            (300.0, 3_366_666, 3_366_667, 3_366_665),
            (60.0, 16_500_000, 16_500_001, 16_499_999),
            (700.0, 1_442_857, 1_442_858, 1_442_856),
        ] {
            let drifts = |interval_ns| {
                let rate = FrameRate::from_hz(hz).unwrap();
                let mut cadence = CameraCadence::new(rate, Duration::from_millis(100));
                feed(&mut cadence, 1, &[interval_ns; 63]);
                cadence.statistics().sustained_drift
            };
            let is_slow = interval_ns as f64 * hz > 1e9;
            assert!(!drifts(interval_ns), "{hz} Hz, {interval_ns} ns");
            assert_eq!(drifts(over), is_slow, "{hz} Hz, {over} ns");
            assert_eq!(drifts(under), !is_slow, "{hz} Hz, {under} ns");
        }
    }

    #[test]
    fn a_clock_that_goes_back_starts_a_new_window_and_keeps_totals() {
        let mut cadence = cadence();
        feed(&mut cadence, 900_000_000, &[PERIOD_NS, DEADLINE_NS + 1]);
        feed(&mut cadence, 5_000, &[PERIOD_NS; 2]);
        let statistics = cadence.statistics();
        assert_eq!(statistics.observed_frames, 6);
        assert_eq!(statistics.nonmonotonic_timestamps, 1);
        assert_eq!(statistics.stall_count, 1);
        assert_eq!(statistics.longest_interval_ns, PERIOD_NS);
        assert_eq!(statistics.drift_ns, 0);
    }

    #[test]
    fn receipt_lag_growth_discounts_the_clock_tolerance_in_each_block() {
        let mut cadence = cadence();
        for frame in 1..=25 {
            observe(
                &mut cadence,
                frame,
                Some(frame * PERIOD_NS),
                frame * 6_500_000,
            );
        }
        // Each block spans 52 ms on the host and 40 ms on the board.
        // Allow one eighth of the host interval plus two ns per block.
        assert_eq!(
            cadence.receipt_lag_growth(),
            Some(Duration::from_nanos(16_499_994))
        );
    }

    #[test]
    fn receipt_lag_needs_consecutive_images_with_both_clocks() {
        for interruption in ["missing", "gap", "board reset", "host reset", "restart"] {
            let mut cadence = cadence();
            for frame in 1..=42 {
                let mut number = frame;
                let mut transfer = Some(frame * PERIOD_NS);
                let mut received = 9_000_000_000 + frame * 7_000_000;
                if frame == 15 {
                    match interruption {
                        "missing" => transfer = None,
                        "board reset" => transfer = Some(1),
                        "host reset" => received = 1,
                        "restart" => cadence.restart(),
                        _ => {}
                    }
                }
                if interruption == "gap" && frame >= 15 {
                    number += 1;
                }
                observe(&mut cadence, number, transfer, received);
                if frame < 39 {
                    assert_eq!(cadence.receipt_lag_growth(), None, "{interruption} {frame}");
                }
            }
            assert!(cadence.receipt_lag_growth().is_some(), "{interruption}");
        }
    }

    #[test]
    fn a_pause_between_two_runs_is_not_an_interval() {
        let mut cadence = cadence();
        let end = feed(&mut cadence, 1, &[PERIOD_NS; 3]);
        cadence.restart();
        assert_eq!(cadence.statistics().observed_rate_hz, None);
        observe(
            &mut cadence,
            1,
            Some(end + 9_000_000_000),
            end + 9_000_000_000,
        );
        let statistics = cadence.statistics();
        assert_eq!(statistics.observed_frames, 5);
        assert_eq!(
            (statistics.stall_count, statistics.longest_interval_ns),
            (0, 0)
        );
    }
}
