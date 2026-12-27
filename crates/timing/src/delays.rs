//! What a camera can be late for without having skipped a pulse.

use std::{collections::BTreeMap, ops::RangeInclusive};

use crate::FrameRate;

/// A delay that ends comes closer to its pulse by at least one part in this many
/// of a period with every frame.
const DELAY_RECOVERY: i128 = 20;

/// The delays that are tolerated.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Delays {
    pub rate: FrameRate,
    /// Largest number of pulses in a row for which a camera may be late.
    pub longest: u64,
}

/// A frame whose time is known.
#[derive(Clone, Debug)]
pub(crate) struct TimedFrame {
    /// Transfer time without the periods since the first group.
    pub phase_ns: i128,
    /// Distance from the expected time in whole periods.
    pub behind: RangeInclusive<u64>,
}

impl Delays {
    /// Whether a delay can bring a late frame to the time of the next one, if the camera has
    /// skipped this many pulses in between. A slow generator hides a part of the recovery.
    pub fn recovers(self, late: &TimedFrame, next: &TimedFrame, skipped: u64) -> bool {
        let period = i128::from(self.rate.period_ns());
        let pulses = i128::from(skipped) + 1;
        let recovered_ns = late.phase_ns - next.phase_ns + (pulses - 1) * period;
        let hidden_ns = pulses * i128::from(self.rate.drift_ns());
        DELAY_RECOVERY * (recovered_ns + hidden_ns) >= pulses * period
    }

    /// Whether a frame may be this many periods late if those of so many pulses before it were
    /// late too. The frames arrive in order, so it takes one more pulse for each period.
    pub fn ends_in_time(self, periods: u64, late_before: u64) -> bool {
        periods <= self.longest.saturating_sub(late_before)
    }

    /// Whether all cameras may have skipped the same pulses, so that the rest of every lag is a
    /// tolerated delay. The groups follow each other. Each has its number and one entry per
    /// camera, `None` if the time of the frame is not known.
    ///
    /// This follows every possible number of skipped pulses from group to group. The number
    /// never decreases. A delay may go on over a skipped pulse, or end with it if its frame
    /// could have come on time.
    ///
    /// Of all ways to the same number only the shortest delay of each camera is kept. So the
    /// answer can be yes although nothing explains all cameras at once, but it is never no if
    /// something does and the expected time is right. While settling that time may be whole
    /// periods too late, which is allowed for. If all frames were late until all cameras skipped
    /// a pulse, it can stay a part of a period too late, which is not.
    pub fn explain_common_skips(self, groups: &[(u64, Vec<Option<TimedFrame>>)]) -> bool {
        let Some((_, first)) = groups.first() else {
            return true;
        };
        // For how many pulses each camera has been late, by the number of common skips.
        let mut before = &vec![None; first.len()];
        let start = -(self.longest as i64);
        let mut ways = BTreeMap::from([(start, vec![0; first.len()])]);
        for (group, frames) in groups {
            let Some(possible) = self.possible_skips(*group, frames) else {
                continue;
            };
            let mut next = BTreeMap::new();
            for skips in possible {
                let late = ways.range(..=skips).filter_map(|(&skips_before, late)| {
                    let cameras = before.iter().zip(late).zip(frames);
                    let late = cameras.map(|((before, &late), frame)| {
                        let before = before.as_ref().map(|frame| (frame, skips_before, late));
                        self.late_pulses(before, frame.as_ref(), skips)
                    });
                    late.collect::<Option<Vec<u64>>>()
                });
                let shortest =
                    late.reduce(|a, b| a.into_iter().zip(b).map(|(a, b)| a.min(b)).collect());
                next.extend(shortest.map(|late| (skips, late)));
            }
            (ways, before) = (next, frames);
        }
        !ways.is_empty()
    }

    /// How many pulses all cameras may have skipped before this group. More than it takes for
    /// every camera to be on time explain nothing more. `None` if no time is known.
    fn possible_skips(
        self,
        group: u64,
        frames: &[Option<TimedFrame>],
    ) -> Option<RangeInclusive<i64>> {
        let behind = || frames.iter().flatten().map(|frame| &frame.behind);
        let least = behind().map(|periods| *periods.start() as i64).max()?;
        let most = behind().map(|periods| *periods.end() as i64).min()?;
        let longest = self.longest as i64;
        // At the start all frames can be late and with them the expected time. Then the number
        // begins below 0.
        let lowest = if group < self.longest { -longest } else { 0 };
        Some((least - longest).max(lowest)..=most.min(least))
    }

    /// For how many pulses in a row a camera is late up to this frame, or `None` if that is no
    /// tolerated delay. `before` is its previous frame with the skips and late pulses up to it.
    fn late_pulses(
        self,
        before: Option<(&TimedFrame, i64, u64)>,
        frame: Option<&TimedFrame>,
        skips: i64,
    ) -> Option<u64> {
        let behind = |frame: &TimedFrame, skips| (*frame.behind.start() as i64) - skips;
        let Some(frame) = frame.filter(|frame| behind(frame, skips) > 0) else {
            return Some(0);
        };
        let mut late_before = 0;
        if let Some((before, skips_before, late)) = before {
            let skipped = skips - skips_before;
            // Otherwise the delay may have ended with a skipped pulse.
            if behind(before, skips_before) > skipped {
                let skipped = skipped as u64;
                if !self.recovers(before, frame, skipped) {
                    return None;
                }
                late_before = late + skipped;
            }
        }
        let is_tolerated = self.ends_in_time(behind(frame, skips) as u64, late_before);
        is_tolerated.then_some(late_before + 1)
    }
}
