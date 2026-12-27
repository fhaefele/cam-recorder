//! Edits of the shared Live presentation. A viewport refers to one
//! generation of the cameras, in stored pixels before orientation.

use crate::{
    board::Crop,
    configuration::{Configuration, Generation},
    image_thread::MAX_CROP_PIXELS,
    picture::Region,
    services::Presentation,
};
use cam_recorder_model::CameraName;
use serde_json::{Value, json};

pub(crate) struct Edit<'a> {
    pub(crate) generation: Generation,
    pub(crate) credentials: Option<Credentials<'a>>,
}

pub(crate) struct Credentials<'a> {
    pub(crate) client: &'a str,
    pub(crate) run: &'a str,
    pub(crate) lease: Option<&'a str>,
    pub(crate) unclaimed_epoch: Option<&'a str>,
}

impl Credentials<'_> {
    pub(crate) fn accepted(&self, check: &Presentation) -> bool {
        matches!(
            (self.lease, self.unclaimed_epoch),
            (Some(value), None) | (None, Some(value)) if !value.is_empty()
        ) && check(self.client, self.run, self.lease, self.unclaimed_epoch)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Viewport {
    pub(crate) revision: u64,
    pub(crate) camera: CameraName,
    pub(crate) region: Option<Region>,
    pub(crate) scale: f64,
}

impl Viewport {
    /// Keep framing the selected camera when its sensor area changes.
    /// The old crop and scale belong to the previous acquisition.
    pub(crate) fn initial(config: &Configuration, selected: Option<CameraName>) -> Option<Self> {
        Some(Self {
            revision: 1,
            camera: selected
                .filter(|camera| config.cameras.contains_key(camera))
                .or_else(|| config.cameras.keys().next().copied())?,
            region: None,
            scale: 1.0,
        })
    }

    pub(crate) fn changed(
        mut self,
        config: &Configuration,
        current: Option<Self>,
    ) -> Result<Self, &'static str> {
        if current.map(|v| v.revision) != Some(self.revision) {
            return Err("the viewport has changed");
        }
        // Keep revision numbers exactly representable in a browser.
        if self.revision >= (1 << 53) - 1 {
            return Err("the viewport revision is exhausted");
        }
        if !(0.125..=16.0).contains(&self.scale) || (self.region.is_none() && self.scale != 1.0) {
            return Err("invalid viewport scale");
        }
        if let Some(crop) = self.crop() {
            crop.checked(config)?;
        } else if !config.cameras.contains_key(&self.camera) {
            return Err("unknown camera");
        }
        self.revision += 1;
        Ok(self)
    }

    pub(crate) fn crop(self) -> Option<Crop> {
        Some(Crop {
            camera: self.camera,
            region: self.region?,
        })
    }

    pub(crate) fn document(self) -> Value {
        json!({
            "revision": self.revision,
            "camera": self.camera.as_str(),
            "mode": if self.region.is_some() { "native" } else { "fit" },
            "scale": self.scale,
            "region": self.region,
        })
    }
}

impl Crop {
    pub(crate) fn checked(self, config: &Configuration) -> Result<Self, &'static str> {
        let shown = config.cameras.get(&self.camera).ok_or("unknown camera")?;
        if !self.region.is_within(shown.width, shown.height)
            || self.region.pixels() > MAX_CROP_PIXELS
        {
            return Err("this part of the image cannot be shown");
        }
        Ok(self)
    }
}
