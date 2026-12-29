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
            let change =
                u16::from(sample.abs_diff(below[next])) + u16::from(row[next].abs_diff(below[x]));
            let pixel = if settings.clipping && sample >= CLIPPED_FROM {
                CLIPPED
            } else if change >= minimum {
                if only {
                    ink
                } else {
                    ink.map(|channel| channel - channel / 4 + grey / 4)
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
