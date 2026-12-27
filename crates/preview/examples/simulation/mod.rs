//! Cameras that do not exist, for the examples and the tests.
#![allow(dead_code, reason = "each program uses a part of it")]

use cam_recorder_config::{DeclaredSession, Settings};
use cam_recorder_images::{CameraPool, ImageLease, ImagePool, ImageShape, SlotLayout};
use cam_recorder_model::{CameraName, PixelFormat};
use std::{collections::BTreeMap, num::NonZeroU32, os::unix::net::UnixStream};

/// A session file with these cameras: number, width, height and orientation.
/// `preview` holds lines of its section `[preview]`.
pub fn settings(
    cameras: &[(u8, u64, u64, u16)],
    format: PixelFormat,
    rate_hz: u32,
    preview: &str,
) -> Settings {
    let cameras: String = cameras
        .iter()
        .map(|(number, width, height, orientation)| {
            format!(
                "[camera{number}]\nhardware_id = \"sim-{number}0\"\nroi = [0, 0, {width}, {height}]\n\
                 orientation_degrees = {orientation}\n"
            )
        })
        .collect();
    let text = format!(
        "schema_version = 2\n\
         [hardware]\nboard_serial = \"simulated\"\nframe_rate_hz = {rate_hz}\npulse_width_us = 5\n\
         [camera]\npixel_format = \"{format}\"\nexposure_time_us = 1000\n{cameras}\
         [recording]\ndirectory = \"/recordings\"\npre_trigger_frames = 5\npost_trigger_frames = 5\n\
         [preview]\n{preview}\n"
    );
    let session = DeclaredSession::parse(text.as_bytes());
    let session = session.unwrap_or_else(|error| panic!("{error}\n{text}"));
    session.settings().clone()
}

/// The image pool of a recorder with the camera side in the same process.
pub struct Cameras {
    pub pool: ImagePool,
    side: CameraPool,
}

impl Cameras {
    pub fn new(settings: &Settings, slots: u32) -> Self {
        let shapes: BTreeMap<_, _> = settings
            .cameras
            .iter()
            .map(|(&name, camera)| {
                let region = camera.settings.readout_region;
                (
                    name,
                    ImageShape::new(region, settings.pixel_format).unwrap(),
                )
            })
            .collect();
        let layout = SlotLayout::new(&shapes).unwrap();
        let pool = ImagePool::allocate(layout, NonZeroU32::new(slots).unwrap(), 4 << 30).unwrap();
        let (recorder, camera) = UnixStream::pair().unwrap();
        pool.send_to(&recorder).unwrap();
        let side = CameraPool::receive_from(&camera).unwrap();
        Self { pool, side }
    }

    /// A group with the sample that `sample` gives for camera, column and row.
    /// Nothing if all slots are in use.
    pub fn group(&self, sample: impl Fn(CameraName, usize, usize) -> u16) -> Option<ImageLease> {
        self.side.add_grant(self.pool.grant()?).unwrap();
        let mut slot = self.side.begin().unwrap();
        for image in slot.images() {
            let (camera, shape) = (image.camera(), image.shape());
            let mut delivered = Vec::with_capacity(shape.bytes());
            for y in 0..shape.height() {
                for x in 0..shape.width() {
                    let sample = sample(camera, x, y) & shape.format().max_sample();
                    match shape.format() {
                        PixelFormat::Mono8 => delivered.push(sample as u8),
                        // Cameras send wider samples at the upper end.
                        format => {
                            let shift = 16 - format.significant_bits();
                            delivered.extend((sample << shift).to_le_bytes());
                        }
                    }
                }
            }
            image.fill(&delivered).unwrap();
        }
        Some(self.pool.accept(slot.finish()).unwrap())
    }
}
