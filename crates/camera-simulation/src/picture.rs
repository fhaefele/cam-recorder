//! The content of the simulated images.

use cam_recorder_images::ImageShape;
use cam_recorder_model::{CameraName, PixelFormat};

/// Samples at the start of each row that tell where it comes from.
const MARK: usize = 8;

/// The value of one sample as the recorder stores it.
///
/// The first samples of each row hold the camera, the pulse and the row, so an
/// image, a row or a part of one that is in the wrong place has wrong values. The
/// rest is a pattern that differs between cameras and rows.
pub fn sample(camera: CameraName, pulse: u64, x: usize, y: usize, format: PixelFormat) -> u16 {
    let [p0, p1, p2, p3, ..] = pulse.to_le_bytes();
    let [y0, y1, ..] = (y as u64).to_le_bytes();
    let mark: [u8; MARK] = [camera as u8 + 1, p0, p1, p2, p3, y0, y1, 0xa5];
    match mark.get(x) {
        Some(&value) => value.into(),
        None => pattern(camera, x, y) & format.max_sample(),
    }
}

fn pattern(camera: CameraName, x: usize, y: usize) -> u16 {
    (x * 7 + y * 13 + camera as usize * 29) as u16
}

/// The whole image as the recorder stores it.
pub fn stored(camera: CameraName, pulse: u64, shape: ImageShape) -> Vec<u8> {
    let mut image = vec![0; shape.bytes()];
    draw(&mut image, camera, pulse, shape, shape.width(), 0);
    image
}

/// A buffer of the driver, before its first image.
pub fn new_buffer(camera: CameraName, shape: ImageShape) -> Vec<u8> {
    let mut buffer = vec![0; shape.bytes()];
    let shift = shift(shape.format());
    draw(&mut buffer, camera, 0, shape, shape.width(), shift);
    buffer
}

/// Turns the previous image in a buffer into the one of this pulse. Only the
/// start of each row differs, which is fast enough for the rate of real cameras.
pub fn deliver(buffer: &mut [u8], camera: CameraName, pulse: u64, shape: ImageShape) {
    draw(buffer, camera, pulse, shape, MARK, shift(shape.format()));
}

/// Cameras deliver wide samples in the high bits.
fn shift(format: PixelFormat) -> u32 {
    match format {
        PixelFormat::Mono8 => 0,
        PixelFormat::Mono10 | PixelFormat::Mono12 => 16 - format.significant_bits(),
    }
}

fn draw(
    image: &mut [u8],
    camera: CameraName,
    pulse: u64,
    shape: ImageShape,
    columns: usize,
    shift: u32,
) {
    let format = shape.format();
    let bytes = format.bytes_per_sample();
    for (y, row) in image.chunks_mut(shape.row_bytes()).enumerate() {
        for (x, target) in row.chunks_mut(bytes).take(columns).enumerate() {
            let value = sample(camera, pulse, x, y, format) << shift;
            target.copy_from_slice(&value.to_le_bytes()[..bytes]);
        }
    }
}
