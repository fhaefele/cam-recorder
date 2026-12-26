//! Irregular frames of one camera.

use crate::problems::plural;
use cam_recorder_events::FrameTiming;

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
            counts: [
                timing.frame_id_gaps,
                timing.nonmonotonic_timestamps,
                timing.stall_count,
            ],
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
