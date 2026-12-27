//! When the pulses came.

use super::{AlignmentError, CameraFrames, Limits};

/// How much of its distance to a steady frame the expected time follows at least.
/// This averages the jitter.
const FOLLOW: f64 = 0.125;
/// Pulses without a steady frame after which they can be counted at any rate.
const COUNTABLE: f64 = 4.0;
/// Neighbours on each side with which a frame is compared to find the start.
const NEIGHBOURS: usize = 32;

/// Anchors of which every two are compared to measure the clock.
const MAX_COMPARED: usize = 64;

/// Pulses on each side whose anchors give the expected time of a pulse.
const WINDOW: i64 = 8;

/// A frame against the pulses.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Reading {
    /// The pulse whose expected time is the nearest.
    pub(super) slot: i64,
    /// Distance from this time. Positive is late.
    pub(super) phase_ns: f64,
    pub(super) is_steady: bool,
    /// Steady and within the tolerance.
    pub(super) is_anchor: bool,
}

struct Arrival {
    time_ns: f64,
    camera: usize,
    frame: usize,
    is_steady: bool,
}

/// Finds the pulse next to every frame of every camera. The first pulse has an
/// arbitrary number.
pub(super) fn place(
    cameras: &[CameraFrames],
    steady: &[Vec<bool>],
    origin_ns: i64,
    limits: &Limits,
) -> Result<Vec<Vec<Reading>>, AlignmentError> {
    let mut arrivals: Vec<Arrival> = Vec::new();
    for (camera, (frames, steady)) in cameras.iter().zip(steady).enumerate() {
        let frames = frames.frames.iter().zip(steady).enumerate();
        arrivals.extend(frames.map(|(index, (frame, &is_steady))| Arrival {
            time_ns: (frame.time_ns - origin_ns) as f64,
            camera,
            frame: index,
            is_steady,
        }));
    }
    arrivals.sort_by(|a, b| a.time_ns.total_cmp(&b.time_ns));
    let mut readings: Vec<_> = cameras
        .iter()
        .map(|camera| vec![Reading::default(); camera.frames.len()])
        .collect();
    let start = best_start(&arrivals, limits).ok_or(AlignmentError::NoMatch)?;
    let pulses = Pulses {
        slot: 0,
        time_ns: arrivals[start].time_ns,
    };
    let (before, after) = arrivals.split_at(start);
    let mut place = |arrivals: &mut dyn Iterator<Item = &Arrival>| {
        let mut pulses = pulses;
        for arrival in arrivals {
            let reading = pulses.read(arrival, limits)?;
            readings[arrival.camera][arrival.frame] = reading;
        }
        Ok(())
    };
    place(&mut after.iter())?;
    place(&mut before.iter().rev())?;
    measure_again(&arrivals, &mut readings, limits);
    Ok(readings)
}

/// Compares every frame with the median of the anchors around it. The first pass
/// measures frames of the same pulse against slightly different times.
fn measure_again(arrivals: &[Arrival], readings: &mut [Vec<Reading>], limits: &Limits) {
    let offset = |arrival: &Arrival, slot: i64| arrival.time_ns - slot as f64 * limits.period_ns;
    let mut anchors: Vec<(i64, f64)> = Vec::new();
    for arrival in arrivals {
        let reading = readings[arrival.camera][arrival.frame];
        if reading.is_anchor {
            anchors.push((reading.slot, offset(arrival, reading.slot)));
        }
    }
    anchors.sort_by_key(|&(slot, _)| slot);
    let rise_ns = rise_per_pulse(&anchors, limits);
    let mut measured: Option<(i64, f64)> = None;
    let mut around = Vec::new();
    for arrival in arrivals {
        let reading = &mut readings[arrival.camera][arrival.frame];
        let slot = reading.slot;
        if measured.is_none_or(|(known, _)| known != slot) {
            let from = anchors.partition_point(|&(anchor, _)| anchor < slot - WINDOW);
            let to = anchors.partition_point(|&(anchor, _)| anchor <= slot + WINDOW);
            around.clear();
            around.extend(
                anchors[from..to]
                    .iter()
                    .map(|&(anchor, offset)| offset - (anchor - slot) as f64 * rise_ns),
            );
            around.sort_unstable_by(f64::total_cmp);
            let middle = around.len() / 2;
            let Some(&upper) = around.get(middle) else {
                continue;
            };
            let lower = around[around.len() - 1 - middle];
            measured = Some((slot, (lower + upper) / 2.0));
        }
        if let Some((_, expected)) = measured {
            reading.phase_ns = offset(arrival, slot) - expected;
            reading.is_anchor = reading.is_steady && reading.phase_ns.abs() <= limits.tolerance_ns;
        }
    }
}

/// How much longer the pulses are apart than configured, as far as that is
/// possible. It matters at low rates only. The median of many pairs is exact
/// even for a few frames.
fn rise_per_pulse(anchors: &[(i64, f64)], limits: &Limits) -> f64 {
    let step = anchors.len().div_ceil(MAX_COMPARED).max(1);
    let compared: Vec<_> = anchors.iter().step_by(step).collect();
    let mut rises = Vec::new();
    for (index, a) in compared.iter().enumerate() {
        let later = compared[index..].iter().filter(|b| b.0 > a.0);
        rises.extend(later.map(|b| (b.1 - a.1) / (b.0 - a.0) as f64));
    }
    rises.sort_unstable_by(f64::total_cmp);
    let largest = limits.drift_ns(1.0);
    let middle = rises.get(rises.len() / 2);
    middle.map_or(0.0, |rise| rise.clamp(-largest, largest))
}

/// The steady frame that has the same phase as most of its neighbours. A single
/// frame that is late would put all others in the wrong place.
fn best_start(arrivals: &[Arrival], limits: &Limits) -> Option<usize> {
    let steady: Vec<usize> = (0..arrivals.len())
        .filter(|&index| arrivals[index].is_steady)
        .collect();
    let agreeing = |place: usize| {
        let from = place.saturating_sub(NEIGHBOURS);
        let neighbours = &steady[from..steady.len().min(place + NEIGHBOURS + 1)];
        let time_ns = arrivals[steady[place]].time_ns;
        let agreeing = neighbours.iter().map(|&neighbour| {
            let distance = arrivals[neighbour].time_ns - time_ns;
            let periods = (distance / limits.period_ns).round();
            let tolerance_ns = limits.tolerance_ns + limits.drift_ns(periods.abs());
            (distance - periods * limits.period_ns).abs() <= tolerance_ns
        });
        agreeing.filter(|agrees| *agrees).count()
    };
    let places = (0..steady.len()).rev();
    Some(steady[places.max_by_key(|&place| agreeing(place))?])
}

#[derive(Clone, Copy)]
struct Pulses {
    slot: i64,
    time_ns: f64,
}

impl Pulses {
    fn read(&mut self, arrival: &Arrival, limits: &Limits) -> Result<Reading, AlignmentError> {
        let periods = ((arrival.time_ns - self.time_ns) / limits.period_ns).round();
        let drift_ns = limits.drift_ns(periods.abs());
        if drift_ns > limits.tolerance_ns / 2.0 + limits.drift_ns(COUNTABLE) {
            return Err(AlignmentError::Pause);
        }
        let expected_ns = self.time_ns + periods * limits.period_ns;
        let phase_ns = arrival.time_ns - expected_ns;
        let slot = self.slot + periods as i64;
        // Following this much, the expected time stays behind a clock that is off
        // by no more than the tolerance.
        let follow = (drift_ns / limits.tolerance_ns).clamp(FOLLOW, 1.0);
        let behind_ns = limits.drift_ns(1.0 / FOLLOW).min(limits.tolerance_ns);
        let tolerance_ns = limits.tolerance_ns + behind_ns + drift_ns;
        let is_anchor = arrival.is_steady && phase_ns.abs() <= tolerance_ns;
        if is_anchor {
            *self = Self {
                slot,
                time_ns: expected_ns + phase_ns * follow,
            };
        }
        Ok(Reading {
            slot,
            phase_ns,
            is_steady: arrival.is_steady,
            is_anchor,
        })
    }
}
