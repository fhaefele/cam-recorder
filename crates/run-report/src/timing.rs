//! What the recorder counts about the frames of one camera.

use crate::problems::plural;
use cam_recorder_events::FrameTiming;

/// The numbers of a camera that only rise until it is started again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Totals {
    frames: u64,
    /// Those of an [`Irregularity`], if a line tells them.
    irregular: Option<[u64; 3]>,
}

impl Totals {
    pub(crate) fn of(timing: &FrameTiming) -> Self {
        Self {
            frames: timing.observed_frames,
            irregular: Some(irregular_counts(timing)),
        }
    }

    pub(crate) fn of_frames(frames: u64) -> Self {
        Self {
            frames,
            irregular: None,
        }
    }

    pub(crate) fn has_gap(&self) -> bool {
        self.irregular.is_some_and(|[gaps, ..]| gaps > 0)
    }

    /// Takes later numbers. Returns whether none of them is lower than before.
    pub(crate) fn go_on(&mut self, now: Self) -> bool {
        let mut all_rose = now.frames >= self.frames;
        self.frames = self.frames.max(now.frames);
        for (known, now) in self
            .irregular
            .iter_mut()
            .flatten()
            .zip(now.irregular.iter().flatten())
        {
            all_rose &= *now >= *known;
            *known = *now.max(known);
        }
        self.irregular = self.irregular.or(now.irregular);
        all_rose
    }
}

fn irregular_counts(timing: &FrameTiming) -> [u64; 3] {
    [
        timing.frame_id_gaps,
        timing.nonmonotonic_timestamps,
        timing.stall_count,
    ]
}

/// What does not happen with a sound camera. The recorder counts from the start
/// of the acquisition, so each number runs on in every later line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Irregularity {
    counts: [u64; 3],
    drifts: bool,
}

const NAMES: [(&str, &str); 3] = [
    ("gap in the frame IDs", "gaps in the frame IDs"),
    ("timestamp out of order", "timestamps out of order"),
    ("stall", "stalls"),
];

impl Irregularity {
    pub(crate) fn of(timing: &FrameTiming) -> Option<Self> {
        let found = Self {
            counts: irregular_counts(timing),
            drifts: timing.sustained_drift,
        };
        (found.drifts || found.counts != [0; 3]).then_some(found)
    }

    /// Whether this is worth another entry after one that began with `first`. A
    /// camera that stalls again and again gets one for each doubling.
    pub(crate) fn is_news_after(&self, first: &Self) -> bool {
        let mut counts = self.counts.iter().zip(first.counts);
        self.drifts && !first.drifts
            || counts.any(|(&now, first)| now > first && now >= first.saturating_mul(2))
    }

    /// Both together, with the higher numbers.
    pub(crate) fn with(self, later: &Self) -> Self {
        Self {
            counts: std::array::from_fn(|index| self.counts[index].max(later.counts[index])),
            drifts: self.drifts || later.drifts,
        }
    }

    /// `last` is what the counts have become since.
    pub(crate) fn describe(&self, last: &Self, camera: &str) -> String {
        let counts = NAMES.iter().zip(self.counts.iter().zip(last.counts));
        let counts = counts.filter(|(_, (_, last))| *last > 0);
        let mut found: Vec<_> = counts
            .map(|((one, many), (&first, last))| {
                if first == last {
                    plural(last, one, many)
                } else {
                    format!("{first} to {}", plural(last, one, many))
                }
            })
            .collect();
        if last.drifts {
            found.push("a lasting drift".into());
        }
        format!("camera {camera} has irregular frames: {}", found.join(", "))
    }
}
