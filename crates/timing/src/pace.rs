//! How much the pulse counter rises at least and at most while the generator runs.
//!
//! Every reading limits all later ones in both directions. The last reading alone is not
//! enough: in each direction it leaves room for about one pulse, and that would add up from
//! reading to reading. A counter that runs at half the rate would go unnoticed. Both limits
//! are straight lines, so of all readings the strictest one is enough, and it stays the
//! strictest until a later one takes its place.
//!
//! Which one is the strictest is decided without any rounding. Otherwise each reading could take
//! the place of a slightly stricter one, and that would add up again.

use std::cmp::Ordering;

use cam_recorder_events::HostNanos;

use crate::{
    FrameRate,
    tolerances::{COUNTER_SPREAD_NS, HOST_CLOCK_TOLERANCE, at_least, at_most, signed_ns},
};

/// Compares a time that is `factor` times what was measured with the time of so many periods.
/// Both fractions are a numerator and a denominator. Only years are too long for the products.
pub(crate) fn compare_exactly(
    measured_ns: i128,
    factor: (i128, i128),
    periods: u64,
    period_ns: (i128, i128),
) -> Ordering {
    let time = (measured_ns * factor.0).saturating_mul(period_ns.1);
    time.cmp(&(i128::from(periods) * factor.1).saturating_mul(period_ns.0))
}

/// A pulse that the counter had not shown at some time. All later ones follow at the highest
/// rate at best.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NotYetShown {
    /// Counted from 0. Nothing is known about the time of the first pulse, so it is at least 1.
    pulse: u64,
    at: HostNanos,
}

impl NotYetShown {
    /// `began` is a time before a reading found that many pulses.
    pub fn new(pulses: u64, began: HostNanos) -> Self {
        Self {
            pulse: pulses.max(1),
            at: began,
        }
    }

    /// The most pulses that a reading can find that ends then.
    pub fn most_pulses(self, rate: FrameRate, ended: HostNanos) -> u64 {
        let elapsed_ns = at_most(signed_ns(ended, self.at).max(0));
        // This pulse needs no time.
        let more = rate.most_periods(elapsed_ns + COUNTER_SPREAD_NS);
        more.saturating_add(self.pulse + 1)
    }

    /// The one of both that allows fewer pulses. `later` is from a later reading.
    pub fn stricter(self, rate: FrameRate, later: Self) -> Self {
        let elapsed = compare_exactly(
            signed_ns(later.at, self.at),
            (HOST_CLOCK_TOLERANCE + 1, HOST_CLOCK_TOLERANCE),
            later.pulse - self.pulse,
            rate.shortest_period_ns(),
        );
        if elapsed.is_ge() { later } else { self }
    }
}

/// Pulses that the counter had shown at some time. All later ones follow at the lowest rate at
/// worst.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AlreadyShown {
    pulses: u64,
    by: HostNanos,
}

impl AlreadyShown {
    /// `ended` is a time after a reading found that many pulses.
    pub const fn new(pulses: u64, ended: HostNanos) -> Option<Self> {
        let pulses = match pulses {
            0 => return None,
            // Nothing is known about the time of the first pulse. One more period is enough in
            // any case, so a generator that stops after it is found too.
            1 => 0,
            pulses => pulses,
        };
        Some(Self { pulses, by: ended })
    }

    /// Whether the counter must have shown more than that many pulses then, if the generator
    /// still runs.
    pub fn needs_more_than(self, pulses: u64, rate: FrameRate, began: HostNanos) -> bool {
        let most_ns = rate.most_ns(pulses + 1 - self.pulses) + COUNTER_SPREAD_NS;
        at_least(signed_ns(began, self.by)) > most_ns
    }

    /// The one of both after which pulses are due sooner. `later` is from a later reading.
    pub fn stricter(self, rate: FrameRate, later: Self) -> Self {
        let elapsed = compare_exactly(
            signed_ns(later.by, self.by),
            (HOST_CLOCK_TOLERANCE - 1, HOST_CLOCK_TOLERANCE),
            later.pulses - self.pulses,
            rate.longest_period_ns(),
        );
        if elapsed.is_le() { later } else { self }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HZ: f64 = 200.0;
    const MS: f64 = 1e6;

    fn at(ms: f64) -> HostNanos {
        HostNanos(1_000_000_000 + (ms * MS) as u64)
    }

    #[test]
    fn a_generator_has_stopped_if_a_pulse_is_missing_at_the_lowest_rate() {
        let rate = FrameRate::from_hz(HZ).unwrap();
        // The host may measure an eighth more. The first pulse may come nearly a period sooner
        // than the others, and one more period is allowed for it.
        for (before, now, periods) in [(1, 1, 2.0), (1, 2, 3.0), (2, 2, 1.0), (2, 3, 2.0)] {
            let shown = AlreadyShown::new(before, at(0.0)).unwrap();
            let latest = (periods * 5.001_001 + 0.01) * 8.0 / 7.0;
            assert!(!shown.needs_more_than(now, rate, at(latest - 0.001)));
            assert!(shown.needs_more_than(now, rate, at(latest + 0.001)));
        }
        assert!(AlreadyShown::new(0, at(0.0)).is_none());
    }
}
