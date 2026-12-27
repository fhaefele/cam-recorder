//! From a camera image to a file for the browser.

use cam_recorder_display::{Image, Reduction, Samples, Settings, grayscale, png};
use cam_recorder_images as images;
use cam_recorder_model::PixelFormat;
use jpeg_encoder::{ColorType, Encoder};
use serde::Serialize;

/// A part of a camera image in sensor pixels, as it is stored and not turned.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Region {
    pub(crate) x: usize,
    pub(crate) y: usize,
    pub(crate) width: usize,
    pub(crate) height: usize,
}

impl Region {
    pub(crate) fn whole(width: usize, height: usize) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    pub(crate) fn pixels(self) -> usize {
        self.width * self.height
    }

    pub(crate) fn is_within(self, width: usize, height: usize) -> bool {
        let fits = |start: usize, length: usize, limit: usize| {
            length > 0 && start.checked_add(length).is_some_and(|end| end <= limit)
        };
        fits(self.x, self.width, width) && fits(self.y, self.height, height)
    }
}

/// Every so many pixels of a row and of a column are shown, so that the picture
/// is not larger than wanted.
///
/// The others are left out and not averaged. Every shown pixel is a sample of
/// the camera, so noise, clipping and sharpness look as they are, and most of the
/// image does not even have to be read.
pub(crate) fn step(width: usize, height: usize, max_width: usize, max_height: usize) -> usize {
    let needed = |pixels: usize, limit: usize| pixels.div_ceil(limit.max(1));
    needed(width, max_width)
        .max(needed(height, max_height))
        .max(1)
}

/// The upper 8 bits of the samples of a region.
///
/// The memory is kept for the next image of the same camera.
#[derive(Debug, Default)]
pub(crate) struct Excerpt {
    region: Region,
    step: usize,
    samples: Vec<u8>,
    row: Vec<u8>,
}

impl Excerpt {
    pub(crate) fn copy(&mut self, image: &images::Image, region: Region, step: usize) {
        let shape = image.shape();
        self.region = region;
        self.step = step;
        self.samples.clear();
        self.row.resize(shape.row_bytes(), 0);
        let columns = region.x..region.x + region.width;
        for y in (region.y..region.y + region.height).step_by(step) {
            image.copy_rows(y..y + 1, &mut self.row);
            if shape.format() == PixelFormat::Mono8 {
                let row = &self.row[columns.clone()];
                self.samples.extend(row.iter().step_by(step));
            } else {
                let shift = shape.format().significant_bits() - 8;
                let (row, _) = self.row.as_chunks::<2>();
                let row = row[columns.clone()].iter().step_by(step);
                let upper = row.map(|&bytes| (u16::from_le_bytes(bytes) >> shift) as u8);
                self.samples.extend(upper);
            }
        }
    }

    pub(crate) fn pixels(&self) -> usize {
        self.samples.len()
    }

    pub(crate) fn picture(&self, settings: &Settings, low_bandwidth: bool) -> Picture {
        let region = self.region;
        let image = Image {
            width: region.width.div_ceil(self.step),
            height: region.height.div_ceil(self.step),
            samples: Samples::Eight(&self.samples),
        };
        let mut histogram = [0; 256];
        for &sample in &self.samples {
            histogram[usize::from(sample)] += 1;
        }
        let lossless = || png(&image, settings, Reduction::None);
        let file = if low_bandwidth && self.step > 1 && !settings.has_overlay() {
            self.jpeg(image.width, image.height, settings)
                .unwrap_or_else(lossless)
        } else {
            lossless()
        };
        Picture {
            region,
            step: self.step,
            histogram,
            file,
        }
    }

    // Encode only our private display copy, after returning the camera lease.
    // Even a very narrow image with many padded blocks must fit the file allowance.
    fn jpeg(&self, width: usize, height: usize, settings: &Settings) -> Option<Vec<u8>> {
        let samples = grayscale(&self.samples, width, height, settings);
        let mut file = vec![0; self.pixels() * 2 + 4096];
        let mut output = &mut file[..];
        Encoder::new(&mut output, 80)
            .encode(
                &samples,
                width.try_into().ok()?,
                height.try_into().ok()?,
                ColorType::Luma,
            )
            .ok()?;
        let remaining = output.len();
        file.truncate(file.len() - remaining);
        Some(file)
    }
}

pub(crate) struct Picture {
    pub(crate) region: Region,
    pub(crate) step: usize,
    /// Of the samples before any display setting.
    pub(crate) histogram: [u32; 256],
    pub(crate) file: Vec<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_is_never_larger_than_wanted() {
        assert_eq!(step(2448, 2048, 640, 480), 5);
        assert_eq!(step(640, 480, 640, 480), 1);
        assert_eq!(step(641, 480, 640, 480), 2);
        assert_eq!(step(100, 2000, 640, 480), 5);
        for width in 1..200_usize {
            let step = step(width, 1, 16, 16);
            assert!(width.div_ceil(step) <= 16);
        }
    }

    #[test]
    fn regions_have_to_lie_within_the_image() {
        let region = |x, y, width, height| Region {
            x,
            y,
            width,
            height,
        };
        assert!(region(0, 0, 8, 4).is_within(8, 4));
        assert!(region(7, 3, 1, 1).is_within(8, 4));
        for outside in [
            region(1, 0, 8, 4),
            region(0, 1, 8, 4),
            region(0, 0, 0, 4),
            region(usize::MAX, 0, 2, 1),
        ] {
            assert!(!outside.is_within(8, 4), "{outside:?}");
        }
    }
}
