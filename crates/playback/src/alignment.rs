//! Which images of several cameras belong to the same Frame Trigger pulse.
//!
//! A camera can skip a pulse while the numbers of its frames stay consecutive,
//! so the order of the images proves nothing. Their transfer times do, but a
//! transfer can be late, sometimes by more than a whole period. An image that is
//! late by exactly one period looks like an image of the next pulse. Showing it
//! there would be wrong and look right, so every image needs a proof.
//!
//! # What is assumed
//!
//! Pulses come at a constant rate, a pulse causes at most one frame, and frames
//! of a camera arrive in order and never before their pulse. All times come from
//! one clock. The *tolerance* is half a millisecond, or a sixth of a period if
//! that is less. No wrong image is shown as certain as long as
//!
//! - the times of all frames on time deviate from their pulses by less than half a
//!   period minus the tolerance, from the earliest to the latest,
//! - a delayed camera comes closer to its pulses by at least a hundredth of a
//!   period with every frame until it is on time again,
//! - it skips no pulse between the start of a delay of half a period or more and
//!   the first frame with a time that is on time again, and
//! - the pulse rate is within 200 ppm of the configured one.
//!
//! The second and the third limit are ones of principle. A camera that stays late
//! by exactly one period, or that is late by one period and then skips a pulse,
//! has the times of a camera that skipped a pulse earlier. For the same reason,
//! two cameras that are always apart by about one period, because their exposure
//! or readout time is wrong, look as if one of them had started a pulse later.
//!
//! # What is proven from it
//!
//! All distances below are in periods. An image at a wrong pulse is off by at
//! least 1. Each step may be wrong about the time of an image by a fixed amount
//! that is clearly less, however long the recording is, because no step builds on
//! the result of the same step for another image. Frames on time are less than 0.5
//! apart.
//!
//! 1. A frame is *on time* if the frames after it keep the distance of one period.
//!    A delay would become shorter by 0.01 with each of them, so after n of them
//!    the first one has to be closer than half of that, 0.005 n, to all of them.
//!    The other half is 25 times what the clock can hide. At most 30 are compared,
//!    so a frame on time can still be late by 0.15 more than usual. Those that
//!    follow are not judged by this. There have to be enough for the usual jitter,
//!    three for every 100 Hz, so 7 with the first one at 200 Hz, or all in a
//!    shorter recording. A lost frame among them could have been the one that ended
//!    a delay before a skipped pulse, so there may be none, at the start of a
//!    recording as anywhere else.
//! 2. The frames on time of all cameras together show when the pulses come. This
//!    measures the clock again and again, so that its error counts only from one
//!    such frame to the next: less than 0.05, as they may be 250 pulses apart at
//!    most. The expected time can stay behind the clock by the tolerance as well,
//!    but frames on time are closer than 0.5 by at least as much. So such a frame
//!    is off by less than 0.5 + 0.15 + 0.05 from there, and its nearest pulse
//!    within the tolerance is its own. It is an *anchor*.
//! 3. From an anchor on, every frame belongs at least as many pulses later as it is
//!    frames later. If it comes no more than 0.2 after just that pulse, none was
//!    skipped: a frame after a skipped pulse comes at least 1 - 0.5 - 0.15 - 0.05 =
//!    0.3 after it. Then the pulses of all frames in between are known as well,
//!    late or lost ones included.
//! 4. Back from an anchor, the frames are counted until one is missing or comes
//!    more than 0.2 before the counted pulse. If a pulse was skipped after a frame
//!    that does not come so early, this frame was late by more than half a period,
//!    which the third limit excludes.
//! 5. Two anchors that are as many pulses apart as they are frames apart had no
//!    skipped pulse between them.
//!
//! Evidence that contradicts itself proves nothing. If a camera seems to have
//! skipped fewer pulses at a later anchor than at an earlier one, the earlier one
//! was late.
//!
//! An image with a known pulse is still shown only if it arrived within the
//! tolerance of the expected time or together with an image of another camera.
//! Everything else is [`Cell::Uncertain`]. [`Cell::Missing`] means that the camera
//! has no image of this pulse. A frame without a known pulse can belong to every
//! one between its known neighbours, and after the last of them to every one up to
//! 0.7 after its arrival, because by step 2 no frame comes earlier than that.

mod camera;
mod grid;

use camera::{Known, Slots};
use grid::Reading;
use std::fmt;

/// How far the pulse rate may be from the configured one.
const CLOCK_TOLERANCE: f64 = 200e-6;
/// Jitter of 0.33 ms was measured. It must stay small against the period.
const SHORTEST_PERIOD_NS: f64 = 1_000_000.0;
const LARGEST_TOLERANCE_NS: f64 = 500_000.0;
/// What the exposure and readout times of two cameras may leave unexplained in
/// the long run. Up to 0.02 ms were measured.
const LARGEST_BIAS_NS: f64 = 200_000.0;
/// All cameras together.
const MAX_CELLS: i64 = 4 << 20;

/// A frame with a transfer time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    /// Counts the frames that the camera delivered.
    pub id: u64,
    /// Transfer time without the part that only this camera's settings cause.
    /// Times of all cameras are on one clock.
    pub time_ns: i64,
    /// The stored image, or `None` if the frame was lost after it had arrived.
    pub image: Option<u64>,
}

/// The frames of one camera in the order of their arrival.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraFrames {
    pub frames: Vec<Frame>,
    /// The ID of the first frame from the Recording Trigger on, if it is certain.
    pub trigger_id: Option<u64>,
}

/// What a camera has at a position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cell {
    Image(u64),
    /// The camera has no image of this pulse.
    Missing,
    /// There may be an image of this pulse, but it is not known which.
    Uncertain,
}

/// The images of all cameras by pulse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alignment {
    first: Option<i64>,
    cameras: Vec<Vec<Cell>>,
}

impl Alignment {
    /// The number of pulses from the first to the last one with a frame.
    pub fn len(&self) -> u64 {
        self.cameras.first().map_or(0, |cells| cells.len() as u64)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The first position relative to the pulse of the earliest trigger frame, or
    /// `None` if that pulse is not known. A camera without any known pulse does
    /// not count, but each of the others could have the earliest one.
    pub fn first_trigger_relative(&self) -> Option<i64> {
        self.first
    }

    /// `None` outside of the recording.
    pub fn cell(&self, camera: usize, position: u64) -> Option<Cell> {
        let cells = self.cameras.get(camera)?;
        cells.get(usize::try_from(position).ok()?).copied()
    }
}

/// Why no alignment can be offered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlignmentError {
    /// The configured rate is too high or not a rate.
    Rate,
    /// A frame number does not increase.
    FrameNumbers,
    TimeWentBack,
    NoTriggerTime,
    /// Too long without a frame on time to count the pulses.
    Pause,
    TooLong,
    /// Fewer than two cameras follow the same pulses.
    NoMatch,
    /// Two cameras are always apart by a time that nothing explains.
    Bias,
}

impl fmt::Display for AlignmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Rate => "the frame rate is above 1000 Hz or unusable, so timestamps cannot tell its pulses apart",
            Self::FrameNumbers => "the frame numbers of a camera do not increase",
            Self::TimeWentBack => "frame grabber timestamps go backwards",
            Self::NoTriggerTime => {
                "recording has no frame grabber timestamp for the Trigger Frame"
            }
            Self::Pause => "no frame arrived as expected for too long to count the pulses",
            Self::TooLong => "the timestamps span more positions than can be shown",
            Self::Bias => {
                "the cameras are constantly further apart than their exposure and readout times explain"
            }
            Self::NoMatch => {
                "frame grabber timestamps have no confident cross-camera matches; the recording may be too short"
            }
        })
    }
}

impl std::error::Error for AlignmentError {}

/// The distances that decide, all in nanoseconds.
#[derive(Clone, Copy, Debug)]
struct Limits {
    period_ns: f64,
    /// Images further apart are not shown together.
    tolerance_ns: f64,
}

impl Limits {
    fn new(rate_hz: f64) -> Result<Self, AlignmentError> {
        let period_ns = 1e9 / rate_hz;
        if !(period_ns.is_finite() && period_ns >= SHORTEST_PERIOD_NS) {
            return Err(AlignmentError::Rate);
        }
        let tolerance_ns = LARGEST_TOLERANCE_NS.min(period_ns / 6.0);
        Ok(Self {
            period_ns,
            tolerance_ns,
        })
    }

    /// How far the pulses can drift away from the configured rate.
    fn drift_ns(&self, periods: f64) -> f64 {
        periods * self.period_ns * CLOCK_TOLERANCE
    }
}

/// Finds the pulse of every image, or says why that is impossible.
pub fn align(rate_hz: f64, cameras: &[CameraFrames]) -> Result<Alignment, AlignmentError> {
    let limits = Limits::new(rate_hz)?;
    for camera in cameras {
        let pairs = || camera.frames.windows(2);
        if pairs().any(|pair| pair[1].id <= pair[0].id) {
            return Err(AlignmentError::FrameNumbers);
        }
        if pairs().any(|pair| pair[1].time_ns < pair[0].time_ns) {
            return Err(AlignmentError::TimeWentBack);
        }
        if let (Some(first), Some(last)) = (camera.frames.first(), camera.frames.last())
            && last.id - first.id > MAX_CELLS as u64
        {
            return Err(AlignmentError::TooLong);
        }
    }
    let origin = cameras.iter().flat_map(|camera| camera.frames.first());
    let origin = origin.map(|frame| frame.time_ns).min().unwrap_or(0);
    let on_time: Vec<_> = cameras
        .iter()
        .map(|camera| camera::on_time(&camera.frames, &limits))
        .collect();
    let mut readings = grid::place(cameras, &on_time, origin, &limits)?;
    let anchored = |readings: &[Vec<Reading>]| {
        let anchored = readings.iter().filter(|r| r.iter().any(|r| r.is_anchor));
        anchored.count()
    };
    if anchored(&readings) < 2 {
        return Err(AlignmentError::NoMatch);
    }
    exclude_biased(&mut readings);
    if anchored(&readings) < 2 {
        return Err(AlignmentError::Bias);
    }
    let slots: Vec<_> = cameras
        .iter()
        .zip(&readings)
        .map(|(camera, readings)| Slots::new(&camera.frames, readings, &limits))
        .collect();

    let has_no_time = |camera: &CameraFrames| {
        let is_trigger = |id| camera.frames.iter().any(|frame| frame.id == id);
        camera.trigger_id.is_some_and(|id| !is_trigger(id))
    };
    if cameras.iter().all(has_no_time) {
        return Err(AlignmentError::NoTriggerTime);
    }
    let used = || slots.iter().filter_map(|slots| slots.range());
    let (Some(first), Some(last)) = (used().map(|r| r.0).min(), used().map(|r| r.1).max()) else {
        return Err(AlignmentError::NoMatch);
    };
    let length = last - first + 1;
    if length.saturating_mul(cameras.len() as i64) > MAX_CELLS {
        return Err(AlignmentError::TooLong);
    }
    let mut cells = vec![vec![Cell::Missing; length as usize]; cameras.len()];
    for (cells, slots) in cells.iter_mut().zip(&slots) {
        for (from, to) in slots.uncertain() {
            let (from, to) = (from.max(first), to.min(last));
            if from <= to {
                cells[(from - first) as usize..=(to - first) as usize].fill(Cell::Uncertain);
            }
        }
    }
    let mut known: Vec<(i64, usize, Known)> = slots
        .iter()
        .enumerate()
        .flat_map(|(camera, slots)| slots.known.iter().map(move |&k| (k.slot, camera, k)))
        .collect();
    known.sort_unstable_by_key(|&(slot, camera, _)| (slot, camera));
    for position in known.chunk_by(|a, b| a.0 == b.0) {
        let shown = shown_together(position.iter().map(|(_, _, known)| known), &limits);
        for (&(slot, camera, known), shown) in position.iter().zip(shown) {
            let image = cameras[camera].frames[known.frame].image;
            cells[camera][(slot - first) as usize] = match image {
                Some(image) if shown => Cell::Image(image),
                Some(_) => Cell::Uncertain,
                None => Cell::Missing,
            };
        }
    }
    let is_image = |cell: &Cell| matches!(cell, Cell::Image(_));
    if !cells.iter().flatten().any(is_image) {
        return Err(AlignmentError::NoMatch);
    }
    Ok(Alignment {
        first: trigger(cameras, &slots).map(|trigger| first - trigger),
        cameras: cells,
    })
}

/// The pulse of the earliest trigger frame.
fn trigger(cameras: &[CameraFrames], slots: &[Slots]) -> Option<i64> {
    let cameras = cameras.iter().zip(slots);
    let possible: Option<Vec<_>> = cameras
        .filter(|(_, slots)| !slots.known.is_empty())
        .map(|(camera, slots)| Some(slots.possible(&camera.frames, camera.trigger_id?)))
        .collect();
    let possible = possible?;
    let certain = possible.iter().filter(|(from, to)| from == to);
    let earliest = certain.filter_map(|&(from, _)| from).min()?;
    let is_earliest = |&(from, _): &(Option<i64>, _)| from.is_some_and(|from| from >= earliest);
    possible.iter().all(is_earliest).then_some(earliest)
}

/// A camera that is always early or late by more than its settings explain could
/// just as well be off by a whole period more, so nothing is known about it.
fn exclude_biased(readings: &mut [Vec<Reading>]) {
    let biases: Vec<_> = readings
        .iter()
        .enumerate()
        .filter_map(|(camera, readings)| {
            let anchors = readings.iter().filter(|reading| reading.is_anchor);
            let mut phases: Vec<_> = anchors.map(|reading| reading.phase_ns).collect();
            phases.sort_unstable_by(f64::total_cmp);
            Some((camera, *phases.get(phases.len() / 2)?))
        })
        .collect();
    let agreeing = strongest(biases.iter().map(|&(_, bias)| bias), LARGEST_BIAS_NS);
    for (&(camera, _), agrees) in biases.iter().zip(agreeing) {
        if !agrees {
            for reading in &mut readings[camera] {
                reading.is_anchor = false;
            }
        }
    }
}

/// Which images of one pulse are shown.
fn shown_together<'a>(
    known: impl ExactSizeIterator<Item = &'a Known> + Clone,
    limits: &Limits,
) -> Vec<bool> {
    let phases = known.clone().map(|known| known.phase_ns);
    let together = strongest(phases, limits.tolerance_ns);
    if together.iter().filter(|&&member| member).count() > 1 {
        return together;
    }
    // Nothing arrived together, so an image can only stand for itself.
    let is_expected = |known: &Known| known.phase_ns.abs() <= limits.tolerance_ns;
    let expected = known.clone().filter(|known| is_expected(known)).count();
    known.map(|k| is_expected(k) && expected == 1).collect()
}

/// The largest group of values that lie within `spread`. If there are several,
/// the tightest one counts, and nothing if that is still not unique.
fn strongest(values: impl ExactSizeIterator<Item = f64> + Clone, spread: f64) -> Vec<bool> {
    let mut best: Option<(usize, f64, f64)> = None;
    let mut is_unique = false;
    for start in values.clone() {
        let members = values
            .clone()
            .filter(|v| (0.0..=spread).contains(&(v - start)));
        let (count, width) = members.fold((0, 0.0_f64), |(count, width), value| {
            (count + 1, width.max(value - start))
        });
        let better = best.is_none_or(|(most, least, _)| (count, -width) > (most, -least));
        let same = best
            .is_some_and(|(most, least, from)| (count, width) == (most, least) && from != start);
        if better {
            (best, is_unique) = (Some((count, width, start)), true);
        } else if same {
            is_unique = false;
        }
    }
    let best = best.filter(|_| is_unique);
    values
        .map(|value| best.is_some_and(|(_, width, start)| (0.0..=width).contains(&(value - start))))
        .collect()
}
