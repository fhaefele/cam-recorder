//! One description for both the browser and the image thread.

use crate::picture::step;
use cam_recorder_config::{Preview as Limits, Settings};
use cam_recorder_model::{CameraName, PixelFormat};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Identifies one acquisition within a preview, even if only orientation changed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Generation(pub(crate) u64);

impl Generation {
    /// The acquisition that started the preview.
    pub const INITIAL: Self = Self(1);
}

#[derive(Default)]
pub(crate) struct Configuration {
    pub(crate) cameras: BTreeMap<CameraName, Shown>,
    pub(crate) description: Value,
}

pub(crate) struct Shown {
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) format: PixelFormat,
    pub(crate) step: usize,
}

impl Configuration {
    pub(crate) fn new(settings: &Settings, limits: &Limits) -> Self {
        let mut cameras = BTreeMap::new();
        let mut descriptions = Vec::new();
        for (&name, camera) in &settings.cameras {
            let applied = &camera.settings;
            let region = applied.readout_region;
            let (width, height) = (region.width() as usize, region.height() as usize);
            cameras.insert(
                name,
                Shown {
                    width,
                    height,
                    format: settings.pixel_format,
                    step: step(
                        width,
                        height,
                        limits.max_width.into(),
                        limits.max_height.into(),
                    ),
                },
            );
            descriptions.push(json!({
                "name": name.as_str(),
                "hardware_id": camera.hardware_id,
                "width": region.width(),
                "height": region.height(),
                // The stored image is turned this far counter-clockwise.
                "turn_clockwise": camera.orientation.degrees(),
                "pixel_format": settings.pixel_format.name(),
                "settings": {
                    "roi": [region.x(), region.y(), region.width(), region.height()],
                    "exposure_time_us": applied.exposure_time_us,
                    "gain_db": applied.gain_db,
                    "black_level": applied.black_level,
                    "gamma": applied.gamma,
                    "reverse_horizontal": applied.reverse_horizontal,
                    "reverse_vertical": applied.reverse_vertical,
                },
            }));
        }
        let description = json!({
            "target_rate_hz": limits.frame_rate_hz,
            "frame_rate_hz": settings.hardware.frame_rate_hz,
            "filename_template": settings.recording.filename.as_str(),
            "writer_workers": settings.recording.writer_workers,
            "cameras": descriptions,
        });
        Self {
            cameras,
            description,
        }
    }
}
