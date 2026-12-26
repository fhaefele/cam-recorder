//! Images whose samples depend on the group, camera, row and column.

use std::{collections::BTreeMap, num::NonZeroU32, os::unix::net::UnixStream};

use cam_recorder_images::{
    AllocateError, CameraPool, FilledSlot, Grant, ImageLease, ImagePool, ImageShape, SlotLayout,
};
use cam_recorder_model::{CameraName, PixelFormat, ReadoutRegion};

pub const PLENTY: u64 = 1 << 30;

pub fn layout(cameras: &[(CameraName, u64, u64, PixelFormat)]) -> SlotLayout {
    let shapes: BTreeMap<_, _> = cameras
        .iter()
        .map(|&(camera, width, height, format)| {
            let region = ReadoutRegion::new(16, 2, width, height).unwrap();
            (camera, ImageShape::new(region, format).unwrap())
        })
        .collect();
    SlotLayout::new(&shapes).unwrap()
}

pub fn allocate(layout: SlotLayout, slots: u32) -> Result<ImagePool, AllocateError> {
    ImagePool::allocate(layout, NonZeroU32::new(slots).unwrap(), PLENTY)
}

/// The camera side of a pool within this process.
pub fn connect(pool: &ImagePool) -> CameraPool {
    let (recorder, camera) = UnixStream::pair().unwrap();
    pool.send_to(&recorder).unwrap();
    CameraPool::receive_from(&camera).unwrap()
}

/// A message as it is on its way. Reading it more than once stands for a message
/// that arrives more than once.
#[derive(Clone, Debug)]
pub struct Sent<const BYTES: usize>([u8; BYTES]);

pub fn send_grant(grant: Grant) -> Sent<{ Grant::BYTES }> {
    Sent(grant.into_bytes())
}

pub fn send_filled(filled: FilledSlot) -> Sent<{ FilledSlot::BYTES }> {
    Sent(filled.into_bytes())
}

impl Sent<{ Grant::BYTES }> {
    pub fn receive(&self) -> Grant {
        Grant::from_bytes(&self.0).unwrap()
    }
}

impl Sent<{ FilledSlot::BYTES }> {
    pub fn receive(&self) -> FilledSlot {
        FilledSlot::from_bytes(&self.0).unwrap()
    }
}

fn sample(group: u64, camera: CameraName, row: usize, column: usize, format: PixelFormat) -> u16 {
    let mixed = (group * 1_000_003 + camera as u64 * 7919 + row as u64 * 257 + column as u64)
        .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (mixed >> 48) as u16 & format.max_sample()
}

fn bytes(group: u64, camera: CameraName, shape: ImageShape, wide: impl Fn(u16) -> u16) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(shape.bytes());
    for row in 0..shape.height() {
        for column in 0..shape.width() {
            let sample = sample(group, camera, row, column, shape.format());
            match shape.format() {
                PixelFormat::Mono8 => bytes.push(sample as u8),
                _ => bytes.extend([wide(sample) as u8, (wide(sample) >> 8) as u8]),
            }
        }
    }
    bytes
}

/// The image as a camera delivers it, with noise in the unused low bits.
pub fn delivered(group: u64, camera: CameraName, shape: ImageShape) -> Vec<u8> {
    let unused = 16 - shape.format().significant_bits();
    let noise = group as u16 & ((1 << unused.min(15)) - 1);
    bytes(group, camera, shape, |sample| (sample << unused) | noise)
}

/// The image as the recorder has to store it.
pub fn stored(group: u64, camera: CameraName, shape: ImageShape) -> Vec<u8> {
    bytes(group, camera, shape, |sample| sample)
}

/// Fills the images of `cameras` with those of `group`.
pub fn fill(pool: &CameraPool, group: u64, cameras: &[CameraName]) -> FilledSlot {
    let mut slot = pool.begin().unwrap();
    for image in slot.images() {
        let (camera, shape) = (image.camera(), image.shape());
        if cameras.contains(&camera) {
            image.fill(&delivered(group, camera, shape)).unwrap();
        }
    }
    slot.finish().unwrap()
}

pub fn assert_holds(lease: &ImageLease, group: u64) {
    for &camera in lease.cameras() {
        let image = lease.image(camera).unwrap();
        let mut read = vec![0; image.shape().bytes()];
        image.copy_rows(0..image.shape().height(), &mut read);
        assert!(
            read == stored(group, camera, image.shape()),
            "{camera} does not hold group {group}"
        );
    }
}
