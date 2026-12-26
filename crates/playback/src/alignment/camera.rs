//! What the frames of one camera say about each other.

use super::{Frame, Limits, grid::Reading};

/// A delay that ends comes closer to its pulse by at least one part in this many
/// of a period with every frame.
const DELAY_RECOVERY: f64 = 20.0;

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

    let mut steady = vec![false; frames.len()];
    // Whether the camera could be recovering from a delay until the end.
    let mut recovers = vec![true; frames.len()];
    let mut lowest = f64::INFINITY;
    for index in (0..frames.len()).rev() {
        if index + 1 < frames.len() {
            let drift = drift(index, index + 1);
            lowest += drift;
            let step = levels[index + 1] - levels[index] - drift;
            recovers[index] = recovers[index + 1] && step <= -limits.period_ns / DELAY_RECOVERY;
        }
        lowest = lowest.min(levels[index]);
        steady[index] = levels[index] - lowest <= limits.late_ns;
    }

    // The lowest level since the last skipped pulse, and where it was seen last.
    let mut base: Option<(f64, usize)> = None;
    for index in 0..frames.len() {
        if !steady[index] {
            continue;
        }
        let expected = base.map(|(level, seen)| level + drift(seen, index));
        base = match expected {
            Some(level) if levels[index] - level <= limits.late_ns => {
                Some((level.min(levels[index]), index))
            }
            _ if recovers[index] => {
                steady[index] = false;
                continue;
            }
            _ => Some((levels[index], index)),
        };
    }
    steady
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
pub(super) const BEGINNING: i64 = i64::MIN;

/// The pulses of the frames of one camera.
pub(super) struct Slots {
    period_ns: f64,
    pub(super) known: Vec<Known>,
    /// Ranges of pulses, both ends included, that can belong to other frames.
    pub(super) uncertain: Vec<(i64, i64)>,
    /// The pulse of every frame, or the latest possible one.
    pub(super) by_frame: Vec<i64>,
}

impl Slots {
    pub(super) fn new(frames: &[Frame], readings: &[Reading], limits: &Limits) -> Self {
        let mut slots = Self {
            period_ns: limits.period_ns,
            known: Vec::with_capacity(frames.len()),
            uncertain: Vec::new(),
            by_frame: readings.iter().map(|reading| reading.slot).collect(),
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
            None => {
                // The frames can be late by any number of periods.
                if let (Some(first), Some(last)) = (readings.first(), readings.last()) {
                    slots.doubt(first.slot, last.slot);
                    slots.doubt(BEGINNING, last.slot);
                }
            }
        }
        slots
    }

    /// The first and last pulse that this camera uses.
    pub(super) fn range(&self) -> Option<(i64, i64)> {
        let known = self.known.iter().map(|known| (known.slot, known.slot));
        known
            .chain(self.uncertain.iter().copied())
            .filter(|&(from, _)| from != BEGINNING)
            .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
    }

    fn know(&mut self, readings: &[Reading], frame: usize, slot: i64) {
        self.by_frame[frame] = slot;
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
