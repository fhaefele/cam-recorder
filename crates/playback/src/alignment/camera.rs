//! What the frames of one camera say about each other.

use super::{Frame, Limits, grid::Reading};

/// A delay ends by at least one part in this many of a period with every frame.
const SLOWEST_RECOVERY: f64 = 100.0;
/// The same for a delay that lasts for the whole of a recording of a few frames.
const RECOVERY_OF_FEW: f64 = 20.0;
/// Frames that differ by no more than this can have the same level. The usual
/// jitter is 0.07 ms to each side.
const LARGEST_WAVER_NS: f64 = 150_000.0;

/// Which frames are neither late nor undecided.
pub(super) fn steady(frames: &[Frame], origin_ns: i64, limits: &Limits) -> Vec<bool> {
    let first_id = frames.first().map_or(0, |frame| frame.id);
    let levels: Vec<f64> = frames
        .iter()
        .map(|frame| {
            let time = (frame.time_ns - origin_ns) as f64;
            time - (frame.id - first_id) as f64 * limits.period_ns
        })
        .collect();
    let drift = |from: usize, to: usize| limits.drift_ns((frames[to].id - frames[from].id) as f64);

    let mut is_late = vec![false; frames.len()];
    let mut lowest = f64::INFINITY;
    for index in (0..frames.len()).rev() {
        if index + 1 < frames.len() {
            lowest += drift(index, index + 1);
        }
        lowest = lowest.min(levels[index]);
        is_late[index] = levels[index] - lowest > limits.late_ns;
    }

    let lasting = Lasting::new(limits.period_ns);
    let few_are_steady = levels.len() < lasting.frames && !recovers(&levels, limits);
    let mut steady = vec![false; frames.len()];
    // The lowest level since the last skipped pulse, and where it was seen last.
    let mut base: Option<(f64, usize)> = None;
    // The first frame since the level has risen.
    let mut risen = 0;
    for index in 0..frames.len() {
        if is_late[index] {
            continue;
        }
        if let Some((level, seen)) = base {
            let expected = level + drift(seen, index);
            if levels[index] - expected <= limits.late_ns {
                base = Some((expected.min(levels[index]), index));
                steady[index] = true;
                risen = index + 1;
                continue;
            }
        }
        if lasting.is_level(&levels[index..]) || (base.is_none() && few_are_steady) {
            // What proves this level also proves it for the frames before.
            for before in risen..=index {
                let distance = (levels[before] - levels[index]).abs();
                steady[before] = !is_late[before] && distance <= limits.late_ns;
            }
            base = Some((levels[index], index));
            risen = index + 1;
        }
    }
    steady
}

/// Whether the camera could be recovering from a delay all the time.
fn recovers(levels: &[f64], limits: &Limits) -> bool {
    let step_ns = limits.period_ns / RECOVERY_OF_FEW;
    let mut steps = levels.windows(2).map(|pair| pair[1] - pair[0]);
    steps.all(|step| step <= -step_ns)
}

/// Tells a level that stays from a delay, which would become shorter.
struct Lasting {
    period_ns: f64,
    waver_ns: f64,
    /// So many that the slowest recovery is clearly larger than the jitter.
    frames: usize,
}

impl Lasting {
    fn new(period_ns: f64) -> Self {
        let waver_ns = LARGEST_WAVER_NS.min(period_ns / 20.0);
        let recovery_ns = period_ns / SLOWEST_RECOVERY;
        Self {
            period_ns,
            waver_ns,
            frames: 1 + (2.0 * waver_ns / recovery_ns).ceil() as usize,
        }
    }

    /// Whether enough frames have the first level before one is lower. Frames
    /// that are late, or whose camera has skipped more pulses, do not disturb.
    fn is_level(&self, levels: &[f64]) -> bool {
        let mut found = 0;
        for level in levels.iter().take(8 * self.frames) {
            let risen_ns = level - levels[0];
            if risen_ns < -self.waver_ns {
                return false;
            }
            let skipped = (risen_ns / self.period_ns).round();
            let is_same = (risen_ns - skipped * self.period_ns).abs() <= self.waver_ns;
            found += usize::from(is_same);
            if found >= self.frames {
                return true;
            }
        }
        false
    }
}

/// A frame whose pulse is known.
#[derive(Clone, Copy, Debug)]
pub(super) struct Known {
    pub(super) frame: usize,
    pub(super) slot: i64,
    /// Distance from the expected time of this pulse.
    pub(super) phase_ns: f64,
    pub(super) is_anchor: bool,
}

/// Stands for the first pulse of the recording in a range.
const BEGINNING: i64 = i64::MIN;
/// Stands for the last pulse of the recording in a range.
const END: i64 = i64::MAX;

/// The pulses of the frames of one camera.
pub(super) struct Slots {
    period_ns: f64,
    pub(super) known: Vec<Known>,
    /// Ranges of pulses, both ends included, that can belong to other frames.
    pub(super) uncertain: Vec<(i64, i64)>,
}

impl Slots {
    pub(super) fn new(frames: &[Frame], readings: &[Reading], limits: &Limits) -> Self {
        let mut slots = Self {
            period_ns: limits.period_ns,
            known: Vec::with_capacity(frames.len()),
            uncertain: Vec::new(),
        };
        let mut previous: Option<usize> = None;
        for (index, reading) in readings.iter().enumerate() {
            if !reading.is_anchor {
                continue;
            }
            match previous {
                Some(previous) => slots.between(frames, readings, previous, index),
                None => slots.before(frames, readings, index),
            }
            slots.know(readings, index, reading.slot);
            previous = Some(index);
        }
        match previous {
            Some(last) => slots.behind(frames, readings, last),
            None if frames.is_empty() => {}
            // The frames can be early or late by any number of periods.
            None => slots.doubt(BEGINNING, END),
        }
        slots
    }

    /// The earliest and the latest pulse of a frame as far as the known ones around
    /// it tell. The frame itself can be lost.
    pub(super) fn possible(&self, frames: &[Frame], id: u64) -> (Option<i64>, Option<i64>) {
        let next = self
            .known
            .partition_point(|known| frames[known.frame].id < id);
        let apart = |known: &Known| frames[known.frame].id.abs_diff(id) as i64;
        let before = next.checked_sub(1).map(|index| &self.known[index]);
        let after = self.known.get(next);
        let latest = after.map(|known| known.slot - apart(known));
        // It is equal to the latest one if the frame itself is known.
        let is_known = after.is_some_and(|known| frames[known.frame].id == id);
        let earliest = before.map(|known| known.slot + apart(known));
        (if is_known { latest } else { earliest }, latest)
    }

    /// The first and last pulse that this camera uses, if it knows any.
    pub(super) fn range(&self) -> Option<(i64, i64)> {
        let known = self.known.iter().map(|known| (known.slot, known.slot));
        known
            .chain(self.uncertain.iter().copied())
            .filter(|&(from, to)| from != BEGINNING && to != END)
            .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
    }

    fn know(&mut self, readings: &[Reading], frame: usize, slot: i64) {
        let periods = (readings[frame].slot - slot) as f64;
        self.known.push(Known {
            frame,
            slot,
            phase_ns: readings[frame].phase_ns + periods * self.period_ns,
            is_anchor: readings[frame].is_anchor,
        });
    }

    fn doubt(&mut self, from: i64, to: i64) {
        if from <= to {
            self.uncertain.push((from, to));
        }
    }

    /// The frames before the first anchor. The first one can take the place of an
    /// anchor if it is steady and clearly closer to one pulse than to any other.
    fn before(&mut self, frames: &[Frame], readings: &[Reading], anchor: usize) {
        if anchor == 0 {
            return;
        }
        let end = readings[anchor].slot;
        let count = |frame: usize| (frames[anchor].id - frames[frame].id) as i64;
        let first = readings[0];
        let is_clear = first.is_steady && first.phase_ns.abs() <= self.period_ns / 4.0;
        if is_clear && first.slot == end - count(0) {
            for frame in 0..anchor {
                self.know(readings, frame, end - count(frame));
            }
            return;
        }
        self.doubt(first.slot.min(end - count(0)), end - 1);
        self.doubt(BEGINNING, end - 1);
    }

    /// The frames between two neighbouring anchors.
    fn between(&mut self, frames: &[Frame], readings: &[Reading], from: usize, to: usize) {
        if from + 1 == to {
            return;
        }
        let (first, last) = (readings[from].slot, readings[to].slot);
        let count = |frame: usize| (frames[frame].id - frames[from].id) as i64;
        if last - first == count(to) {
            for frame in from + 1..to {
                self.know(readings, frame, first + count(frame));
            }
        } else {
            self.doubt(first + 1, last - 1);
        }
    }

    /// The frames after the last anchor. Each belongs to a pulse that is at least
    /// as far away as its count and not later than its time.
    fn behind(&mut self, frames: &[Frame], readings: &[Reading], last: usize) {
        let anchor = readings[last].slot;
        let mut end = anchor;
        for frame in last + 1..frames.len() {
            let earliest = anchor + (frames[frame].id - frames[last].id) as i64;
            let latest = readings[frame].slot;
            if latest <= earliest {
                self.know(readings, frame, earliest);
            } else {
                self.doubt(end + 1, latest);
            }
            end = end.max(earliest).max(latest);
        }
    }
}
