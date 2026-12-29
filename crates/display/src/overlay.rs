//! Colours that mark parts of an image.

use crate::settings::{Colour, Mode, Sensitivity, Settings};

type Rgb = [u8; 3];

const CLIPPED_FROM: u8 = 254;
const CLIPPED: Rgb = [255, 40, 40];

/// Estimate noise from at most 128 × 128 squares, using the median so that
/// isolated highlights don't hide detail in the shadows. The difference of
/// diagonal sums cancels straight horizontal and vertical steps and ramps.
fn noise(source: &[u8], width: usize) -> u16 {
    let height = source.len() / width;
    let mut counts = [0_u16; 511];
    let mut total = 0_u16;
    for y in (1..height).step_by(height.div_ceil(128)) {
        let (above, below) = source.split_at(y * width);
        let a = &above[above.len() - width..];
        let b = &below[..width];
        for x in (1..width).step_by(width.div_ceil(128)) {
            let left = u16::from(a[x - 1]) + u16::from(b[x]);
            let right = u16::from(a[x]) + u16::from(b[x - 1]);
            counts[usize::from(left.abs_diff(right))] += 1;
            total += 1;
        }
    }
    let mut sum = 0_u16;
    for (value, count) in counts.into_iter().enumerate() {
        sum += count;
        if sum > total / 2 {
            return value as u16;
        }
    }
    0
}

fn threshold(noise: u16, sensitivity: Sensitivity) -> u16 {
    // Both gradients and the noise probe combine four samples with the
    // same weight. For Gaussian noise six median absolute deviations are
    // about four standard deviations. Allow for rounding to display levels.
    match sensitivity {
        Sensitivity::Low => (8 * noise + 4).max(12),
        Sensitivity::Auto => (6 * noise + 2).max(6),
        Sensitivity::High => (4 * noise + 1).max(2),
    }
}

/// A lone outlier changes just one diagonal of each square around it. A
/// slanted edge can do the same, but continues across the next square along
/// the edge. Look for a second contrast measurement sharing neither pixel.
fn supported(
    source: &[u8],
    size: (usize, usize),
    x: usize,
    y: usize,
    diagonals: (u8, u8),
    minimum: u16,
) -> bool {
    let (width, height) = size;
    if width == 1 || height == 1 {
        return true;
    }
    let (down, up) = diagonals;
    let needed = minimum.div_ceil(2).max(u16::from(down.max(up)) / 4);
    let sample = |x, y| source[y * width + x];
    let confirms = |a: u8, b| u16::from(a.abs_diff(b)) >= needed;
    // At a repeated boundary both measurements came from the same pair.
    if x + 1 == width {
        return y + 1 < height && confirms(sample(x - 1, y), sample(x - 1, y + 1));
    }
    if y + 1 == height {
        return confirms(sample(x, y - 1), sample(x + 1, y - 1));
    }
    if u16::from(down.min(up)) >= needed {
        return true;
    }
    if down > up {
        (y > 0 && x + 2 < width && confirms(sample(x + 1, y - 1), sample(x + 2, y)))
            || (x > 0 && y + 2 < height && confirms(sample(x - 1, y + 1), sample(x, y + 2)))
    } else {
        (x > 0 && y > 0 && confirms(sample(x, y - 1), sample(x - 1, y)))
            || (x + 2 < width
                && y + 2 < height
                && confirms(sample(x + 2, y + 1), sample(x + 1, y + 2)))
    }
}

/// Fade from half to three-quarters ink over eight display levels of step.
fn tint(ink: Rgb, grey: u8, excess: u16) -> Rgb {
    let opacity = 128 + 4 * excess.min(16);
    let base = (u16::from(grey) * (256 - opacity)) >> 8;
    ink.map(|channel| (if channel == 0 { base } else { base + opacity }) as u8)
}

/// Marks what `source` has and draws it over `shown`, the same image after other
/// settings. The result has three bytes per pixel.
pub(crate) fn draw(source: &[u8], shown: &[u8], width: usize, settings: &Settings) -> Vec<u8> {
    let mut colours = Vec::with_capacity(3 * source.len());
    let Some(peaking) = settings.peaking else {
        for (&value, &grey) in source.iter().zip(shown) {
            colours.extend(if value >= CLIPPED_FROM {
                CLIPPED
            } else {
                [grey; 3]
            });
        }
        return colours;
    };
    let minimum = threshold(noise(source, width), peaking.sensitivity);
    let ink: Rgb = match peaking.colour {
        Colour::Green => [0, 255, 0],
        Colour::Cyan => [0, 255, 255],
        Colour::Magenta => [255, 0, 255],
        Colour::Yellow => [255, 255, 0],
    };
    let only = peaking.mode == Mode::Only;
    let size = (width, source.len() / width);
    for (y, (row, background)) in source
        .chunks_exact(width)
        .zip(shown.chunks_exact(width))
        .enumerate()
    {
        let below = source.get((y + 1) * width..(y + 2) * width).unwrap_or(row);
        for (x, (&sample, &grey)) in row.iter().zip(background).enumerate() {
            // In a 2 × 2 square the sum of absolute diagonal differences is
            // the larger absolute gradient along x or y, each smoothed across
            // its two neighbours. Repeat the boundary to handle thin crops.
            let next = (x + 1).min(width - 1);
            let down = sample.abs_diff(below[next]);
            let up = row[next].abs_diff(below[x]);
            let change = u16::from(down) + u16::from(up);
            let pixel = if settings.clipping && sample >= CLIPPED_FROM {
                CLIPPED
            } else if change >= minimum && supported(source, size, x, y, (down, up), minimum) {
                if only {
                    ink
                } else {
                    tint(ink, grey, change - minimum)
                }
            } else if only {
                [0; 3]
            } else {
                [grey; 3]
            };
            colours.extend(pixel);
        }
    }
    colours
}
