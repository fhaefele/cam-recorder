//! Relative sharpness on a stationary target under steady lighting.
//!
//! On the preview worker, copy only the requested areas, give the image group
//! back, then call [`Meter::measure`] once per new frame. No measurement holds
//! an image slot or depends on what the browser shows.

use crate::picture::Region;
use cam_recorder_images::{Image, ImageShape};
use cam_recorder_model::{CameraName, PixelFormat};
use std::collections::BTreeMap;

pub(crate) mod live;

const MAX_SIDE: usize = 512;
const MAX_ROW: usize = 64 * 1024;

/// A rectangle in sensor pixels relative to the top left of the readout,
/// before orientation or display adjustments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area(Region);

impl Area {
    /// Each side must have 8 to 512 samples. Even the smallest area then has
    /// several independent neighbourhoods in which to look for detail.
    pub fn new(x: usize, y: usize, width: usize, height: usize) -> Option<Self> {
        let region = Region {
            x,
            y,
            width,
            height,
        };
        ((8..=MAX_SIDE).contains(&width)
            && (8..=MAX_SIDE).contains(&height)
            && region.is_within(usize::MAX, usize::MAX))
        .then_some(Self(region))
    }
}

/// All native samples of one area, and space to copy one row next time.
pub struct Frame {
    area: Area,
    shape: ImageShape,
    samples: Vec<u16>,
    row: Vec<u8>,
}

impl Frame {
    /// Returns nothing if the area lies outside this image or the buffers
    /// cannot be prepared. The image API copies whole rows, so also bound
    /// the work and storage for a single source row to 64 KiB.
    pub fn copy(image: &Image<'_>, area: Area) -> Option<Self> {
        Self {
            area,
            shape: image.shape(),
            samples: Vec::new(),
            row: Vec::new(),
        }
        .reuse(image, area)
    }

    /// Like [`Self::copy`], reusing both buffers. Failure leaves no old frame
    /// that could be mistaken for a new one.
    pub fn reuse(mut self, image: &Image<'_>, area: Area) -> Option<Self> {
        let shape = image.shape();
        let region = area.0;
        if !region.is_within(shape.width(), shape.height()) || shape.row_bytes() > MAX_ROW {
            return None;
        }
        self.samples.clear();
        self.samples.try_reserve_exact(region.pixels()).ok()?;
        self.row.clear();
        self.row.try_reserve_exact(shape.row_bytes()).ok()?;
        self.row.resize(shape.row_bytes(), 0);
        let columns = region.x..region.x + region.width;
        for y in region.y..region.y + region.height {
            image.copy_rows(y..y + 1, &mut self.row);
            if shape.format() == PixelFormat::Mono8 {
                self.samples
                    .extend(self.row[columns.clone()].iter().copied().map(u16::from));
            } else {
                let (words, _) = self.row.as_chunks::<2>();
                self.samples.extend(
                    words[columns.clone()]
                        .iter()
                        .copied()
                        .map(u16::from_le_bytes),
                );
            }
        }
        self.row.fill(0);
        self.area = area;
        self.shape = shape;
        Some(self)
    }

    fn score(&self) -> Result<f64, Quality> {
        let full = self.shape.format().max_sample();
        let pixels = self.samples.len();
        // A bright speck cannot rescue a dark patch. Keep dim detail if at
        // least one percent of the selection rises above the bottom 1/64.
        let mut lit = 0;
        // The first native code at or above 99.5% of the sensor range.
        let near_white = full - full / 200;
        let mut clipped = 0;
        for &sample in &self.samples {
            lit += usize::from(sample > full / 64);
            clipped += usize::from(sample >= near_white);
        }
        if lit < pixels.div_ceil(100).max(2) {
            return Err(Quality::Dark);
        }
        if clipped * 20 >= pixels {
            return Err(Quality::Clipped);
        }

        // Every overlapping square of four pixels contributes. Horizontal
        // and vertical differences of the two column and row sums reinforce
        // edges. The difference between the two diagonal sums cancels such
        // edges. For independent noise each of the three differences has the
        // same expected squared magnitude, so subtract twice the diagonal
        // energy from the other two. This estimates detail, not lens position.
        let width = self.area.0.width;
        let mut edges = 0_u64;
        let mut diagonal = 0_u64;
        let mut support = 0;
        let mut squares = 0_usize;
        let spike = i64::from(full / 8);
        let threshold = (u64::from(full + 1) / 128).pow(2);
        for rows in self.samples.windows(width * 2).step_by(width) {
            let (top, bottom) = rows.split_at(width);
            for (upper, lower) in top.windows(2).zip(bottom.windows(2)) {
                let [a, b, c, d] = [upper[0], upper[1], lower[0], lower[1]].map(i64::from);
                let x = a - b + c - d;
                let y = a + b - c - d;
                let cross = a - b - c + d;
                // One hot pixel contributes its full squared intensity to
                // the noise estimate. Ignore a square dominated by a lone
                // extreme value, but keep edges (two samples on either side).
                if cross.abs() > spike {
                    let mut levels = [a, b, c, d];
                    levels.sort_unstable();
                    let [low, left, right, high] = levels;
                    if left - low > 4 * (high - left) || high - right > 4 * (right - low) {
                        continue;
                    }
                }
                squares += 1;
                let energy = (x * x + y * y) as u64;
                edges += energy;
                diagonal += (cross * cross) as u64;
                support += usize::from(energy >= threshold);
            }
        }
        // Require an edge with spatial support even in a quiet patch.
        if support < squares.div_ceil(512).max(8) {
            return Err(Quality::LowDetail);
        }
        // For independent read noise the uncertainty of the mean energy
        // falls as 1/sqrt(N). Leave a conservative margin for overlapping
        // squares while allowing weak, consistent detail in a large area.
        let excess = edges.saturating_sub(2 * diagonal) as f64;
        if excess <= 24.0 * diagonal as f64 / (squares as f64).sqrt() {
            return Err(Quality::Noisy);
        }
        let detail = excess / squares as f64;
        Ok(detail.sqrt() / (2.0 * f64::from(full)))
    }
}

/// Only a reliable frame contributes to the peak.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Quality {
    Reliable,
    Dark,
    Clipped,
    LowDetail,
    Noisy,
}

/// Progress through one continuous adjustment of the lens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Sweep {
    Seeking,
    Rising,
    Confirmed,
    Unstable,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reading {
    /// Root mean square change per pixel as a fraction of the sensor range.
    /// Meaningful only for comparisons on the same target.
    pub score: Option<f64>,
    /// Best score sustained for two successive reliable frames since reset.
    pub peak: Option<f64>,
    pub quality: Quality,
    pub sweep: Sweep,
    /// Available only after passing through a sustained maximum.
    pub relative_percent: Option<f64>,
}

struct History {
    area: Area,
    shape: ImageShape,
    peak: Option<f64>,
    pass: Pass,
}

/// A pause breaks the evidence for movement, but leaves the best score
/// available for comparison when the operator comes back to the camera.
#[derive(Default)]
struct Pass {
    previous: Option<f64>,
    low: Option<f64>,
    crest: Option<f64>,
    confirmed: bool,
}

impl Pass {
    fn observe(&mut self, score: Option<f64>, peak: &mut Option<f64>) -> Sweep {
        let Some(current) = score else {
            *self = Self::default();
            return Sweep::Seeking;
        };
        let Some(last) = self.previous.replace(current) else {
            return Sweep::Seeking;
        };
        // Require two readings on the same side of each threshold.
        // A single bright or dark frame cannot establish either extreme.
        let lower = last.min(current);
        let higher = last.max(current);
        if higher > 1.5 * lower {
            return Sweep::Unstable;
        }
        *peak = Some(peak.map_or(lower, |best| best.max(lower)));
        let low = self.low.get_or_insert(higher);
        *low = low.min(higher);
        if *low < 0.9 * lower {
            self.crest = Some(self.crest.map_or(lower, |best| best.max(lower)));
        }
        let Some(crest) = self.crest else {
            return Sweep::Seeking;
        };
        if higher < 0.9 * crest {
            self.confirmed = true;
        }
        if self.confirmed {
            Sweep::Confirmed
        } else {
            Sweep::Rising
        }
    }
}

/// Independent comparisons for the four camera positions.
#[derive(Default)]
pub struct Meter {
    cameras: BTreeMap<CameraName, History>,
}

impl Meter {
    /// Start again after changing the scene or lighting of one camera.
    pub fn reset(&mut self, camera: CameraName) {
        self.cameras.remove(&camera);
    }

    /// Call when acquisition restarts or verified camera settings change,
    /// even if the image dimensions remain the same.
    pub fn reset_all(&mut self) {
        self.cameras.clear();
    }

    /// Moving or resizing the area, or changing the image dimensions or
    /// bit depth, starts a new comparison on this camera alone.
    pub fn measure(&mut self, camera: CameraName, frame: &Frame) -> Reading {
        self.record(camera, frame.area, frame.shape, frame.score())
    }

    fn record(
        &mut self,
        camera: CameraName,
        area: Area,
        shape: ImageShape,
        result: Result<f64, Quality>,
    ) -> Reading {
        let fresh = || History {
            area,
            shape,
            peak: None,
            pass: Pass::default(),
        };
        let history = self.cameras.entry(camera).or_insert_with(fresh);
        if history.area != area || history.shape != shape {
            *history = fresh();
        }
        let score = result.ok();
        let sweep = history.pass.observe(score, &mut history.peak);
        let relative_percent = match (sweep, score, history.peak) {
            (Sweep::Confirmed, Some(current), Some(best)) => {
                Some(100.0 * (current / best).min(1.0))
            }
            _ => None,
        };
        Reading {
            score,
            peak: history.peak,
            quality: result.err().unwrap_or(Quality::Reliable),
            sweep,
            relative_percent,
        }
    }
}

#[cfg(test)]
mod tests;
