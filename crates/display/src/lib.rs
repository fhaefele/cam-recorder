//! Turns camera images into PNG files for a browser.
//!
//! Without display settings the file has the exact samples, with 10 and 12 bits
//! moved to the upper end of 16. With settings it has 8 bits and is meant for
//! looking at only. The image itself never changes.
//!
//! Images are not turned. The browser does that, so that it happens once.

mod contrast;
mod overlay;
mod settings;

pub use settings::{InvalidSettings, Settings};

use png::{BitDepth, ColorType, Compression, Encoder, Filter};
use std::borrow::Cow;

/// An image as the camera delivered it, row by row.
#[derive(Clone, Copy, Debug)]
pub struct Image<'a> {
    pub width: usize,
    pub height: usize,
    pub samples: Samples<'a>,
}

#[derive(Clone, Copy, Debug)]
pub enum Samples<'a> {
    Eight(&'a [u8]),
    /// Right-aligned, with 9 to 16 bits in use.
    Sixteen {
        samples: &'a [u16],
        bits: u8,
    },
}

/// How many pixels of a row and of a column become one, to save time where the
/// browser would make the image smaller anyway.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reduction {
    None,
    Half,
    Quarter,
}

impl Reduction {
    pub fn factor(self) -> usize {
        match self {
            Self::None => 1,
            Self::Half => 2,
            Self::Quarter => 4,
        }
    }
}

/// Makes a PNG file of an image.
///
/// A reduced image has 8 bits. Clipping and edges can be a single pixel wide, so
/// with them an image is never reduced.
///
/// # Panics
///
/// If the image does not have `width` times `height` samples.
pub fn png(image: &Image, settings: &Settings, reduction: Reduction) -> Vec<u8> {
    let count = match image.samples {
        Samples::Eight(samples) => samples.len(),
        Samples::Sixteen { samples, .. } => samples.len(),
    };
    assert_eq!(
        count,
        image.width * image.height,
        "samples of a whole image"
    );

    if let (Samples::Sixteen { samples, bits }, false, Reduction::None) =
        (image.samples, settings.changes_image(), reduction)
    {
        let shift = 16 - u32::from(bits);
        let bytes: Vec<u8> = samples
            .iter()
            .flat_map(|sample| (sample << shift).to_be_bytes())
            .collect();
        return encode(
            image.width,
            image.height,
            ColorType::Grayscale,
            BitDepth::Sixteen,
            &bytes,
        );
    }
    let source = eight_bits(image.samples);
    // Edges only uses the source for both marks. No background needs adjusting.
    let mut shown = if settings
        .peaking
        .is_some_and(|p| p.mode == settings::Mode::Only)
    {
        Cow::Borrowed(source.as_ref())
    } else {
        grayscale(&source, image.width, image.height, settings)
    };
    if settings.has_overlay() {
        let colours = overlay::draw(&source, &shown, image.width, settings);
        return encode(
            image.width,
            image.height,
            ColorType::Rgb,
            BitDepth::Eight,
            &colours,
        );
    }
    let factor = reduction.factor();
    let (width, height) = (image.width.div_ceil(factor), image.height.div_ceil(factor));
    if factor > 1 {
        shown = reduce(&shown, image.width, factor).into();
    }
    encode(width, height, ColorType::Grayscale, BitDepth::Eight, &shown)
}

/// Apply local contrast and HDR to the 8-bit display samples. Coloured
/// overlays still need the original samples and a lossless colour image.
pub fn grayscale<'a>(
    samples: &'a [u8],
    width: usize,
    height: usize,
    settings: &Settings,
) -> Cow<'a, [u8]> {
    assert_eq!(samples.len(), width * height, "samples of a whole image");
    let mut shown = Cow::Borrowed(samples);
    if let Some(contrast) = &settings.local_contrast {
        shown = contrast::equalize(&shown, width, height, contrast).into();
    }
    if let Some(level) = settings.hdr_level {
        let brighter = contrast::brighten(level);
        shown = shown
            .iter()
            .map(|&sample| brighter[usize::from(sample)])
            .collect();
    }
    shown
}

fn eight_bits(samples: Samples) -> Cow<[u8]> {
    match samples {
        Samples::Eight(samples) => samples.into(),
        Samples::Sixteen { samples, bits } => {
            let shift = u32::from(bits).saturating_sub(8);
            samples
                .iter()
                .map(|sample| (sample >> shift) as u8)
                .collect()
        }
    }
}

/// The mean of every square. The squares at the right and lower edge can be
/// smaller.
fn reduce(samples: &[u8], width: usize, factor: usize) -> Vec<u8> {
    let mut reduced = Vec::with_capacity(samples.len() / (factor * factor) + width);
    let mut sums = vec![0_u32; width.div_ceil(factor)];
    for rows in samples.chunks(width * factor) {
        sums.fill(0);
        for row in rows.chunks_exact(width) {
            for (sum, square) in sums.iter_mut().zip(row.chunks(factor)) {
                *sum += square.iter().map(|&sample| u32::from(sample)).sum::<u32>();
            }
        }
        let height = rows.len() / width;
        reduced.extend(sums.iter().enumerate().map(|(column, sum)| {
            let count = (height * factor.min(width - column * factor)) as u32;
            ((sum + count / 2) / count) as u8
        }));
    }
    reduced
}

fn encode(width: usize, height: usize, colour: ColorType, depth: BitDepth, data: &[u8]) -> Vec<u8> {
    let mut file = Vec::with_capacity(data.len() / 2 + 1024);
    let mut encoder = Encoder::new(&mut file, width as u32, height as u32);
    encoder.set_color(colour);
    encoder.set_depth(depth);
    // The file only travels within this machine, so time counts and not size.
    encoder.set_compression(Compression::Fastest);
    encoder.set_filter(Filter::Up);
    let written = encoder.write_header().and_then(|mut writer| {
        writer.write_image_data(data)?;
        writer.finish()
    });
    written.expect("an image with pixels fits into memory");
    file
}
