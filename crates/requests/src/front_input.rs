use cam_recorder_config::GpioEdge;

use crate::{MonotonicNanos, RecordingRequest, RequestSource};

/// The level of Front GPI0 at one moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputSample {
    /// When the level was read, not when the sample was passed on.
    pub at: MonotonicNanos,
    pub high: bool,
}

/// Turns samples of Front GPI0 into requests, one for each clean active edge.
///
/// A new level counts once it has lasted for the debounce time. The request
/// carries the time of the first sample with that level. The first sample of all
/// only sets the level to start from, so an input that is active at the start
/// makes no request until it was inactive for the debounce time.
///
/// # Samples
///
/// Whoever reads the input passes on the samples in the order they were taken.
/// Samples between two others of the same level may be left out. The first and the
/// last sample of every level may not, because the time between them decides about
/// a request. A request is noticed at the first sample after the debounce time, so
/// one has to follow soon even while the level stays the same.
///
/// A pause between samples delays a request but does not lose or double it, as long
/// as a sample before and one after the edge exist. A pulse that lies between two
/// samples cannot be noticed here. The reader has to report it as a failure when it
/// cannot read the input often enough.
///
/// Only the order of the samples decides about levels, and their times only decide
/// about how long a level lasted. If the time runs backwards behind the start of a
/// new level, that level is timed again from there.
///
/// Every start of the cameras needs a new `FrontInput`, because nobody watched the
/// input in between.
#[derive(Clone, Debug)]
pub struct FrontInput {
    active_high: bool,
    debounce_ns: u64,
    /// The last level that counted. None before the first sample.
    settled_high: Option<bool>,
    /// The first sample of a level that does not count yet.
    changed_at: Option<MonotonicNanos>,
}

impl FrontInput {
    pub fn new(active_edge: GpioEdge, debounce_ms: f64) -> Self {
        Self {
            active_high: active_edge == GpioEdge::Rising,
            // The conversion saturates, and a session has no negative time.
            debounce_ns: (debounce_ms * 1e6).round() as u64,
            settled_high: None,
            changed_at: None,
        }
    }

    pub fn observe(&mut self, sample: InputSample) -> Option<RecordingRequest> {
        let settled_high = *self.settled_high.get_or_insert(sample.high);
        if sample.high == settled_high {
            self.changed_at = None;
            return None;
        }
        let changed_at = match self.changed_at {
            Some(time) if time <= sample.at => time,
            _ => sample.at,
        };
        if sample.at.since(changed_at) < self.debounce_ns {
            self.changed_at = Some(changed_at);
            return None;
        }
        self.settled_high = Some(sample.high);
        self.changed_at = None;
        (sample.high == self.active_high).then_some(RecordingRequest {
            source: RequestSource::FrontGpi0,
            detected: changed_at,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const US: u64 = 1_000;
    const MS: u64 = 1_000_000;

    fn requests(edge: GpioEdge, debounce_ms: f64, samples: &[(u64, u8)]) -> Vec<u64> {
        let mut input = FrontInput::new(edge, debounce_ms);
        samples
            .iter()
            .filter_map(|&(at, level)| {
                input.observe(InputSample {
                    at: MonotonicNanos(at),
                    high: level == 1,
                })
            })
            .map(|request| {
                assert_eq!(request.source, RequestSource::FrontGpi0);
                request.detected.0
            })
            .collect()
    }

    #[test]
    fn an_edge_requests_once_with_the_time_it_began() {
        let samples = [
            (0, 0),
            (100 * US, 1),
            (1099 * US, 1),
            (1100 * US, 1),
            (900 * MS, 1),
        ];
        assert_eq!(requests(GpioEdge::Rising, 1.0, &samples), [100 * US]);
        assert_eq!(requests(GpioEdge::Rising, 1.0, &samples[..3]), []);
    }

    #[test]
    fn an_input_active_at_the_start_has_to_become_inactive_first() {
        let held = [(0, 1), (5 * MS, 1), (900 * MS, 1)];
        assert_eq!(requests(GpioEdge::Rising, 1.0, &held), []);

        // Too short to count as inactive.
        let glitch = [(0, 1), (5 * MS, 0), (5 * MS + 10 * US, 1), (9 * MS, 1)];
        assert_eq!(requests(GpioEdge::Rising, 1.0, &glitch), []);

        let pressed_again = [(0, 1), (MS, 0), (2 * MS, 0), (3 * MS, 1), (4 * MS, 1)];
        assert_eq!(requests(GpioEdge::Rising, 1.0, &pressed_again), [3 * MS]);
    }

    #[test]
    fn a_falling_edge_is_active_low() {
        let samples: Vec<(u64, u8)> = [1, 0, 0, 0, 1, 1, 0, 0]
            .into_iter()
            .enumerate()
            .map(|(index, level)| (index as u64 * MS, level))
            .collect();
        assert_eq!(requests(GpioEdge::Falling, 1.0, &samples), [MS, 6 * MS]);
        assert_eq!(requests(GpioEdge::Rising, 1.0, &samples), [4 * MS]);
    }

    #[test]
    fn contact_bounce_on_both_edges_makes_one_request() {
        let mut samples = vec![(0, 0)];
        for (start, level) in [(MS, 1), (50 * MS, 0)] {
            for bounce in 0..6 {
                samples.push((start + bounce * 200 * US, level ^ (bounce % 2) as u8));
            }
            let settled = start + 6 * 200 * US;
            samples.extend([(settled, level), (settled + MS, level)]);
        }
        assert_eq!(requests(GpioEdge::Rising, 1.0, &samples), [2200 * US]);
    }

    #[test]
    fn without_debounce_every_active_sample_after_an_inactive_one_counts() {
        let samples = [(7, 0), (8, 1), (8, 0), (8, 1), (9, 1)];
        assert_eq!(requests(GpioEdge::Rising, 0.0, &samples), [8, 8]);
    }

    #[test]
    fn a_late_sample_still_confirms_the_edge() {
        let samples = [(0, 0), (MS, 1), (800 * MS, 1), (801 * MS, 0)];
        assert_eq!(requests(GpioEdge::Rising, 1.0, &samples), [MS]);
    }

    #[test]
    fn one_wrong_time_in_the_future_does_not_silence_the_input() {
        let samples = [
            (0, 0),
            (u64::MAX, 1),
            (2 * MS, 1),
            (2500 * US, 1),
            (3 * MS, 1),
        ];
        assert_eq!(requests(GpioEdge::Rising, 1.0, &samples), [2 * MS]);
    }

    #[test]
    fn a_debounce_time_is_rounded_to_nanoseconds() {
        // 0.0011 ms is a little more than 1100 ns in floating point.
        let samples = [(0, 0), (10, 1), (1110, 1)];
        assert_eq!(requests(GpioEdge::Rising, 0.0011, &samples), [10]);
    }

    /// What the input should do, written over the whole recording of samples:
    /// a stretch of equal levels counts if it lasts long enough, and a counting
    /// active stretch requests if the last counting one before was inactive.
    fn model(samples: &[(u64, u8)], active: u8, debounce: u64) -> Vec<u64> {
        let mut settled = samples.first().map_or(0, |&(_, level)| level);
        let mut requests = Vec::new();
        for stretch in samples.chunk_by(|a, b| a.1 == b.1) {
            let (first, level) = stretch[0];
            let (last, _) = stretch[stretch.len() - 1];
            if last - first >= debounce && level != settled {
                settled = level;
                if level == active {
                    requests.push(first);
                }
            }
        }
        requests
    }

    fn ordered_samples() -> impl Strategy<Value = Vec<(u64, u8)>> {
        // Steps around the debounce time, sometimes 0, sometimes long.
        let step = prop_oneof![4 => 0..12_u64, 1 => 40..400_u64];
        prop::collection::vec((step, 0..=1_u8), 0..120).prop_map(|steps| {
            let mut time = 0;
            steps
                .into_iter()
                .map(|(step, level)| {
                    time += step;
                    (time, level)
                })
                .collect()
        })
    }

    proptest! {
        #[test]
        fn random_edges_match_the_model(samples in ordered_samples(), debounce in 0..30_u64) {
            for (edge, active) in [(GpioEdge::Rising, 1), (GpioEdge::Falling, 0)] {
                prop_assert_eq!(
                    requests(edge, debounce as f64 / 1e6, &samples),
                    model(&samples, active, debounce)
                );
            }
        }

        #[test]
        fn leaving_out_samples_inside_a_level_changes_nothing(
            samples in ordered_samples(),
            keep in prop::collection::vec(any::<bool>(), 120),
            debounce in 0..30_u64,
        ) {
            let thinned: Vec<_> = (0..samples.len())
                .filter(|&i| {
                    let inside = i > 0
                        && i + 1 < samples.len()
                        && samples[i - 1].1 == samples[i].1
                        && samples[i + 1].1 == samples[i].1;
                    !inside || keep[i]
                })
                .map(|i| samples[i])
                .collect();
            let debounce = debounce as f64 / 1e6;
            prop_assert_eq!(
                requests(GpioEdge::Rising, debounce, &thinned),
                requests(GpioEdge::Rising, debounce, &samples)
            );
        }

        #[test]
        fn any_order_of_times_keeps_requests_and_inactive_levels_alternating(
            samples in prop::collection::vec((0..100_u64, 0..=1_u8), 0..120),
            debounce in 0..30_u64,
        ) {
            let mut input = FrontInput::new(GpioEdge::Rising, debounce as f64 / 1e6);
            let mut was_inactive = false;
            for (at, level) in samples {
                was_inactive |= level == 0;
                let sample = InputSample { at: MonotonicNanos(at), high: level == 1 };
                if let Some(request) = input.observe(sample) {
                    prop_assert!(was_inactive && level == 1);
                    prop_assert!(request.detected <= sample.at);
                    was_inactive = false;
                }
            }
        }

        #[test]
        fn a_clean_edge_requests_after_any_disorder(
            samples in prop::collection::vec((any::<u64>(), 0..=1_u8), 0..60),
        ) {
            let mut samples = samples;
            samples.extend([(100, 0), (2_000_100, 0), (3_000_000, 1), (4_000_000, 1)]);
            let requests = requests(GpioEdge::Rising, 1.0, &samples);
            prop_assert_eq!(requests.last(), Some(&3_000_000));
        }
    }
}
