//! Colours that mark parts of an image.

use crate::settings::Settings;

type Colour = [u8; 3];

const CLIPPED_FROM: u8 = 254;
const CLIPPED: Colour = [255, 40, 40];
/// Weaker edges are noise.
const EDGE_ABOVE: u16 = 24;
const STRONG_ABOVE: u16 = 150;
const EDGE: Colour = [60, 255, 70];
const STRONG_EDGE: Colour = [255, 90, 70];

/// Marks what `source` has and draws it over `shown`, the same image after other
/// settings. The result has three bytes per pixel.
pub(crate) fn draw(source: &[u8], shown: &[u8], width: usize, settings: &Settings) -> Vec<u8> {
    let mut colours = Vec::with_capacity(3 * source.len());
    for (index, (&sample, &grey)) in source.iter().zip(shown).enumerate() {
        let mut colour = [grey; 3];
        if settings.edges {
            let is_last = (index + 1) % width == 0;
            let right = if is_last { sample } else { source[index + 1] };
            let below = source.get(index + width).copied().unwrap_or(sample);
            let change = u16::from(sample.abs_diff(right)) + u16::from(sample.abs_diff(below));
            let strength = (2 * change).min(255);
            if strength > EDGE_ABOVE {
                let edge = if strength > STRONG_ABOVE {
                    STRONG_EDGE
                } else {
                    EDGE
                };
                let share = 0.7 * f32::from(strength) / 255.0;
                colour = edge.map(|edge| {
                    let grey = f32::from(grey);
                    (grey + (f32::from(edge) - grey) * share).round() as u8
                });
            }
        }
        if settings.clipping && sample >= CLIPPED_FROM {
            colour = CLIPPED;
        }
        colours.extend(colour);
    }
    colours
}
