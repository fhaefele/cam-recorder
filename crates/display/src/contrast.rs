//! Making dark and flat parts of an image visible.

use crate::settings::LocalContrast;
use std::ops::Range;

/// Tiles have at least this many pixels in each direction.
const SMALLEST_TILE: usize = 8;

type Curve = [u8; 256];

/// A logarithmic curve that is steeper in the dark the higher the level is.
pub(crate) fn brighten(level: u8) -> Curve {
    let strength = f64::from(1_u32 << level);
    let scale = 255.0 / strength.ln_1p();
    std::array::from_fn(|value| {
        let value = value as f64 / 255.0;
        ((strength * value).ln_1p() * scale).round() as u8
    })
}

/// Spreads the values of every tile over the whole range and blends between the
/// curves of neighbouring tiles. Black stays black.
pub(crate) fn equalize(
    samples: &[u8],
    width: usize,
    height: usize,
    settings: &LocalContrast,
) -> Vec<u8> {
    let columns = Tiles::new(width, settings.tiles.into());
    let rows = Tiles::new(height, settings.tiles.into());
    let mut curves = Vec::with_capacity(rows.count * columns.count);
    for row in 0..rows.count {
        for column in 0..columns.count {
            let across = columns.range(column);
            let lines = rows
                .range(row)
                .map(|y| &samples[y * width..][across.clone()]);
            curves.push(curve(lines, settings.limit));
        }
    }

    let across: Vec<Blend> = (0..width).map(|x| columns.blend(x)).collect();
    let mut result = Vec::with_capacity(samples.len());
    for (y, line) in samples.chunks_exact(width).enumerate() {
        let down = rows.blend(y);
        let upper = &curves[down.first * columns.count..][..columns.count];
        let lower = &curves[down.second * columns.count..][..columns.count];
        result.extend(line.iter().zip(&across).map(|(&sample, across)| {
            if sample == 0 {
                return 0;
            }
            let value =
                |curves: &[Curve], tile: usize| f32::from(curves[tile][usize::from(sample)]);
            let mix = |curves| {
                let (left, right) = (value(curves, across.first), value(curves, across.second));
                left + (right - left) * across.share
            };
            let (above, below) = (mix(upper), mix(lower));
            (above + (below - above) * down.share).round() as u8
        }));
    }
    result
}

/// The curve that makes all values of a tile equally frequent, except that no
/// value counts more than `limit` times its share. What is cut off is spread over
/// all values.
fn curve<'a>(lines: impl Iterator<Item = &'a [u8]>, limit: u8) -> Curve {
    let mut counts = [0_u32; 256];
    let mut pixels = 0;
    for line in lines {
        pixels += line.len() as u32;
        for &sample in line {
            counts[usize::from(sample)] += 1;
        }
    }
    let most = (u32::from(limit) * pixels / 256).max(1);
    let mut excess = 0;
    for count in &mut counts {
        excess += count.saturating_sub(most);
        *count = (*count).min(most);
    }
    let (each, rest) = (excess / 256, excess as usize % 256);
    for count in &mut counts {
        *count += each;
    }
    let step = 256_usize.checked_div(rest).unwrap_or(1);
    for count in counts.iter_mut().step_by(step).take(rest) {
        *count += 1;
    }
    let mut sum = 0;
    counts.map(|count| {
        sum += count;
        (f64::from(sum) * 255.0 / f64::from(pixels)).round() as u8
    })
}

/// A row or column of tiles whose sizes differ by at most one pixel.
struct Tiles {
    count: usize,
    pixels: usize,
}

/// A pixel between the centres of two tiles.
struct Blend {
    first: usize,
    second: usize,
    /// Of the second tile.
    share: f32,
}

impl Tiles {
    fn new(pixels: usize, wanted: usize) -> Self {
        Self {
            count: wanted.min(pixels / SMALLEST_TILE).max(1),
            pixels,
        }
    }

    fn range(&self, tile: usize) -> Range<usize> {
        tile * self.pixels / self.count..(tile + 1) * self.pixels / self.count
    }

    fn blend(&self, pixel: usize) -> Blend {
        let place = (pixel as f32 + 0.5) * self.count as f32 / self.pixels as f32 - 0.5;
        let first = place.max(0.0) as usize;
        Blend {
            first,
            second: (first + 1).min(self.count - 1),
            share: (place - first as f32).max(0.0),
        }
    }
}
