//! What the frames of one camera say about each other.

use super::{Frame, Limits, grid::Reading};
use std::ops::RangeInclusive;

/// A delay becomes shorter by at least this part of a period with every frame.
const SLOWEST_RECOVERY: f64 = 0.01;
/// Frames on time usually differ by up to this much.
const USUAL_WAVER_NS: f64 = 150_000.0;
/// The most frames that prove the first one of them. They can then be 0.15 periods
/// away from it.
const LONGEST_PROOF: usize = 31;
/// How far, in periods, a frame can seem to be from the pulse that the count of
/// the frames gives. A skipped pulse makes it more.
const NEAR: f64 = 0.2;
/// How much earlier than expected, in periods, the image of a pulse can come: the
/// 0.5, 0.15 and 0.05 of the first two steps.
const EARLIEST: f64 = 0.7;

/// Which frames are proven to be on time by those that follow (step 1).
pub(super) fn on_time(frames: &[Frame], limits: &Limits) -> Vec<bool> {
    // Half of the smallest change of a delay with a frame. The other half leaves
    // room for the clock.
    let change_ns = limits.period_ns * SLOWEST_RECOVERY / 2.0;
    let usual = 1 + (USUAL_WAVER_NS / change_ns).ceil() as usize;
    let needed = usual.min(frames.len()).max(2);
    let starts = 0..frames.len();
    let is_proven = |start| is_steady(&frames[start..], needed, change_ns, limits.period_ns);
    starts.map(is_proven).collect()
}

/// Whether the first frame is on time because those after it stay closer to its
/// level than a delay would. No frame may be missing: it could have been the one
/// that was on time again.
fn is_steady(frames: &[Frame], needed: usize, change_ns: f64, period_ns: f64) -> bool {
    let mut waver_ns = 0.0_f64;
    for (distance, frame) in frames.iter().take(LONGEST_PROOF).enumerate() {
        if frame.id - frames[0].id != distance as u64 {
            return false;
        }
        let time_ns = frame.time_ns.abs_diff(frames[0].time_ns) as f64;
        waver_ns = waver_ns.max((time_ns - distance as f64 * period_ns).abs());
        if distance + 1 >= needed && waver_ns <= distance as f64 * change_ns {
            return true;
        }
    }
    false
}

/// A frame whose pulse is known.
#[derive(Clone, Copy, Debug)]
pub(super) struct Known {
    pub(super) frame: usize,
    pub(super) slot: i64,
    /// Distance from the expected time of this pulse.
    pub(super) phase_ns: f64,
}

/// Stands for the first pulse of the recording in a range.
const BEGINNING: i64 = i64::MIN;
/// Stands for the last pulse of the recording in a range.
const END: i64 = i64::MAX;

/// The pulses of the frames of one camera.
pub(super) struct Slots {
    period_ns: f64,
    pub(super) known: Vec<Known>,
    uncertain: Vec<(i64, i64)>,
    /// The pulse after these ranges, if the last frame can belong to it as well. A
    /// recording does not become longer by that.
    beyond: Option<i64>,
}

impl Slots {
    pub(super) fn new(frames: &[Frame], readings: &[Reading], limits: &Limits) -> Self {
        let mut slots = Self {
            period_ns: limits.period_ns,
            known: Vec::with_capacity(frames.len()),
            uncertain: Vec::new(),
            beyond: None,
        };
        let camera = Camera { frames, readings };
        let anchors = camera.anchors();
        let (Some(&first), Some(&last)) = (anchors.first(), anchors.last()) else {
            if !frames.is_empty() {
                // The frames can be early or late by any number of periods.
                slots.doubt(BEGINNING, END);
            }
            return slots;
        };
        slots.before(&camera, first);
        for pair in anchors.windows(2) {
            slots.know(&camera, pair[0], pair[0]..=pair[0]);
            slots.between(&camera, pair[0], pair[1]);
        }
        slots.know(&camera, last, last..=last);
        slots.behind(&camera, last);
        slots
    }

    /// The earliest and the latest pulse of a frame as far as the known ones around
    /// it tell. The frame itself can be lost.
    pub(super) fn possible(&self, frames: &[Frame], id: u64) -> (Option<i64>, Option<i64>) {
        let next = self
            .known
            .partition_point(|known| frames[known.frame].id < id);
        let apart = |known: &Known| {
            let apart = frames[known.frame].id.abs_diff(id);
            i64::try_from(apart).unwrap_or(i64::MAX)
        };
        let before = next.checked_sub(1).map(|index| &self.known[index]);
        let after = self.known.get(next);
        let latest = after.map(|known| known.slot.saturating_sub(apart(known)));
        // It is equal to the latest one if the frame itself is known.
        let is_known = after.is_some_and(|known| frames[known.frame].id == id);
        let earliest = before.map(|known| known.slot.saturating_add(apart(known)));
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

    /// The pulses, both ends of a range included, that can belong to frames without
    /// a known one.
    pub(super) fn uncertain(&self) -> impl Iterator<Item = (i64, i64)> {
        let beyond = self.beyond.map(|pulse| (pulse, pulse));
        self.uncertain.iter().copied().chain(beyond)
    }

    /// These frames and the anchor answered pulses without a skipped one between
    /// them.
    fn know(&mut self, camera: &Camera, anchor: usize, frames: RangeInclusive<usize>) {
        for frame in frames {
            let slot = camera.counted(anchor, frame);
            self.known.push(Known {
                frame,
                slot,
                phase_ns: camera.phase_ns(frame, slot, self.period_ns),
            });
        }
    }

    fn doubt(&mut self, from: i64, to: i64) {
        if from <= to {
            self.uncertain.push((from, to));
        }
    }

    /// The frames before the first anchor.
    fn before(&mut self, camera: &Camera, anchor: usize) {
        let start = camera.first_with(anchor, 0, self.period_ns);
        if start > 0 {
            let end = camera.counted(anchor, start) - 1;
            let first = camera.readings[0].slot.min(camera.counted(anchor, 0));
            self.doubt(first, end);
            self.doubt(BEGINNING, end);
        }
        if start < anchor {
            self.know(camera, anchor, start..=anchor - 1);
        }
    }

    /// The frames between two neighbouring anchors.
    fn between(&mut self, camera: &Camera, from: usize, to: usize) {
        let (first, last) = (camera.readings[from].slot, camera.readings[to].slot);
        if camera.counted(from, to) == last {
            if from + 1 < to {
                self.know(camera, from, from + 1..=to - 1);
            }
            return;
        }
        let end = camera.last_with(from, to - 1, self.period_ns);
        let start = camera.first_with(to, from + 1, self.period_ns);
        if end >= start {
            // The skipped pulse would be nowhere.
            self.doubt(first + 1, last - 1);
            return;
        }
        if from < end {
            self.know(camera, from, from + 1..=end);
        }
        if end + 1 < start {
            self.doubt(camera.counted(from, end) + 1, camera.counted(to, start) - 1);
        }
        if start < to {
            self.know(camera, to, start..=to - 1);
        }
    }

    /// The frames after the last anchor.
    fn behind(&mut self, camera: &Camera, anchor: usize) {
        let last = camera.frames.len() - 1;
        let end = camera.last_with(anchor, last, self.period_ns);
        if anchor < end {
            self.know(camera, anchor, anchor + 1..=end);
        }
        if end < last {
            let nearest = camera.readings[last].slot;
            let latest = nearest.max(camera.counted(anchor, last));
            self.doubt(camera.counted(anchor, end) + 1, latest);
            let possible = camera.latest(last, self.period_ns);
            self.beyond = (possible > latest).then_some(possible);
        }
    }
}

/// The frames of one camera against the pulses.
struct Camera<'a> {
    frames: &'a [Frame],
    readings: &'a [Reading],
}

impl Camera<'_> {
    /// The frames whose pulse is their nearest one. A camera cannot answer a pulse
    /// that it skipped before, so a frame that says so is not one of them.
    fn anchors(&self) -> Vec<usize> {
        let mut anchors = Vec::new();
        let mut fewest = i64::MAX;
        for frame in (0..self.frames.len()).rev() {
            let skipped = self.readings[frame].slot - self.apart(0, frame);
            if self.readings[frame].is_anchor && skipped <= fewest {
                fewest = skipped;
                anchors.push(frame);
            }
        }
        anchors.reverse();
        anchors
    }

    /// Negative if `to` comes first.
    fn apart(&self, from: usize, to: usize) -> i64 {
        // They are never more than `MAX_CELLS` apart.
        self.frames[to].id.wrapping_sub(self.frames[from].id) as i64
    }

    /// The pulse of a frame if none was skipped between the anchor and it.
    fn counted(&self, anchor: usize, frame: usize) -> i64 {
        self.readings[anchor].slot + self.apart(anchor, frame)
    }

    /// Distance from the expected time of this pulse.
    fn phase_ns(&self, frame: usize, slot: i64, period_ns: f64) -> f64 {
        let reading = self.readings[frame];
        reading.phase_ns + (reading.slot - slot) as f64 * period_ns
    }

    /// How much later than the counted pulse the frame came, in periods.
    fn lateness(&self, anchor: usize, frame: usize, period_ns: f64) -> f64 {
        self.phase_ns(frame, self.counted(anchor, frame), period_ns) / period_ns
    }

    /// The last pulse that can have caused a frame. It can be any earlier one.
    fn latest(&self, frame: usize, period_ns: f64) -> i64 {
        let Reading { slot, phase_ns, .. } = self.readings[frame];
        slot + (phase_ns / period_ns + EARLIEST).floor() as i64
    }

    /// The last frame up to `end` before which the camera skipped no pulse after
    /// the anchor (step 3).
    fn last_with(&self, anchor: usize, end: usize, period_ns: f64) -> usize {
        let mut later = (anchor + 1..=end).rev();
        let last = later.find(|&frame| self.lateness(anchor, frame, period_ns) <= NEAR);
        last.unwrap_or(anchor)
    }

    /// The first frame from `start` on after which the camera skipped no pulse
    /// before the anchor (step 4).
    fn first_with(&self, anchor: usize, start: usize, period_ns: f64) -> usize {
        let earlier = (start..anchor).rev().take_while(|&frame| {
            self.apart(frame, frame + 1) == 1 && self.lateness(anchor, frame, period_ns) >= -NEAR
        });
        earlier.last().unwrap_or(anchor)
    }
}
