//! The thread that turns borrowed images into pictures.

use crate::{
    board::{Board, Crop, End, Frame, Sent},
    handover::{Borrowed, Handover},
    limits::{Memory, ProcessorShare},
    picture::{Excerpt, Picture, Region, step},
};
use cam_recorder_config::{Preview as Limits, Settings};
use cam_recorder_images::Image;
use cam_recorder_model::{CameraName, PixelFormat};
use std::{
    any::Any,
    collections::BTreeMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    time::Duration,
};

/// Of all parts together that one group is shown in, sensor pixel by sensor
/// pixel. A screen with 3840 x 2160 pixels shows no more.
pub(crate) const MAX_CROP_PIXELS: usize = 3840 * 2160;
/// For one pixel of a picture that is being made: its sample, two steps of
/// contrast, three colours, and a file that grows to at most twice its size.
const WORKING_BYTES_PER_PIXEL: u64 = 13;
/// A file with three colours that cannot be compressed.
const FILE_BYTES_PER_PIXEL: f64 = 3.1;
const FILE_OVERHEAD_BYTES: usize = 4096;
/// How long to wait for browsers to take their pictures.
const MEMORY_PAUSE: Duration = Duration::from_millis(20);

pub(crate) struct ImageThread {
    pub(crate) board: Arc<Board>,
    pub(crate) handover: Arc<Handover>,
    cameras: BTreeMap<CameraName, Shown>,
    share: ProcessorShare,
    memory: Memory,
}

/// What the images of a camera have to look like, and how small they get.
struct Shown {
    width: usize,
    height: usize,
    format: PixelFormat,
    step: usize,
}

impl ImageThread {
    pub(crate) fn new(settings: &Settings, board: Arc<Board>, handover: Arc<Handover>) -> Self {
        let limits = &settings.preview;
        let shown = |region: cam_recorder_model::ReadoutRegion| {
            let (width, height) = (region.width() as usize, region.height() as usize);
            let limit = |pixels: u16| usize::from(pixels);
            Shown {
                width,
                height,
                format: settings.pixel_format,
                step: step(
                    width,
                    height,
                    limit(limits.max_width),
                    limit(limits.max_height),
                ),
            }
        };
        let cameras: BTreeMap<_, _> = settings
            .cameras
            .iter()
            .map(|(&name, camera)| (name, shown(camera.settings.readout_region)))
            .collect();
        Self {
            board,
            handover,
            share: ProcessorShare::new(limits.worker_cpu_percent),
            memory: Memory::new(memory_for_files(limits, &cameras)),
            cameras,
        }
    }

    /// Returns when the preview stops or can go on no longer. The recorder and
    /// the browsers are told why.
    pub(crate) fn run(&self) {
        // Nothing of this thread is used after a panic, and what it shares is
        // complete whenever something can panic.
        let result = catch_unwind(AssertUnwindSafe(|| self.show_images()));
        let problem = match result {
            Ok(Ok(())) => return self.handover.want_nothing(),
            Ok(Err(problem)) => problem,
            Err(panic) => format!("internal error: {}", text_of(&*panic)),
        };
        let problem = format!("preview stopped: {problem}");
        self.board.end(End::Failed(problem.clone()));
        self.handover.fail(problem);
    }

    fn show_images(&self) -> Result<(), String> {
        let mut excerpts = Excerpts::default();
        loop {
            self.handover.want_nothing();
            if !self.board.wait_for_demand() {
                return Ok(());
            }
            let Some(group) = self.handover.take(|| self.board.is_stopping()) else {
                return Ok(());
            };
            let work = self.share.start();
            let since = group.since;
            excerpts.copy(&group, &self.cameras, &self.board.wanted_crops())?;
            drop(group);
            match self.pictures(&excerpts) {
                Some((cameras, crops)) => self.board.publish(Frame {
                    since,
                    cameras,
                    crops,
                }),
                None => {
                    self.handover.count_dropped();
                    self.board.pause(MEMORY_PAUSE);
                }
            }
            self.board.pause(self.share.rest(&work));
        }
    }

    /// Nothing if browsers hold too many pictures.
    fn pictures(&self, excerpts: &Excerpts) -> Option<Pictures> {
        let settings = self.board.settings();
        let make = |camera: &CameraName, excerpt: &Excerpt| {
            let pixels = excerpt.pixels() as f64;
            let bytes = (pixels * FILE_BYTES_PER_PIXEL) as usize + FILE_OVERHEAD_BYTES;
            if !self.memory.has_room(bytes) {
                return None;
            }
            let settings = settings.get(camera).copied().unwrap_or_default();
            let Picture {
                region,
                step,
                histogram,
                file,
            } = excerpt.picture(&settings);
            let file = Arc::new(self.memory.count(file));
            Some(Sent {
                region,
                step,
                histogram,
                file,
            })
        };
        let whole = excerpts.cameras.iter();
        let whole: Option<BTreeMap<_, _>> = whole
            .map(|(camera, excerpt)| Some((*camera, make(camera, excerpt)?)))
            .collect();
        // A page whose part is missing here gets the next images.
        let crops = excerpts.crops.iter();
        let crops = crops.filter_map(|(crop, excerpt)| Some((*crop, make(&crop.camera, excerpt)?)));
        Some((whole?, crops.collect()))
    }
}

type Pictures = (BTreeMap<CameraName, Sent>, Vec<(Crop, Sent)>);

/// What is left of the limit for finished files.
fn memory_for_files(limits: &Limits, cameras: &BTreeMap<CameraName, Shown>) -> u64 {
    let largest = cameras.values().map(|camera| camera.width * camera.height);
    let largest = largest.max().unwrap_or(0).min(MAX_CROP_PIXELS) as u64;
    let limit = u64::from(limits.worker_memory_mib) << 20;
    limit.saturating_sub(largest * WORKING_BYTES_PER_PIXEL)
}

/// Copies of what will be shown of one group.
#[derive(Default)]
struct Excerpts {
    cameras: BTreeMap<CameraName, Excerpt>,
    crops: Vec<(Crop, Excerpt)>,
}

impl Excerpts {
    fn copy(
        &mut self,
        group: &Borrowed,
        cameras: &BTreeMap<CameraName, Shown>,
        wanted: &[Crop],
    ) -> Result<(), String> {
        let images = group.images();
        self.cameras
            .retain(|&camera, _| images.cameras().contains(&camera));
        for (&name, camera) in cameras {
            let Some(image) = images.image(name) else {
                continue;
            };
            camera.check(name, &image)?;
            let excerpt = self.cameras.entry(name).or_default();
            let whole = Region::whole(camera.width, camera.height);
            excerpt.copy(&image, whole, camera.step);
        }
        self.crops.clear();
        let mut pixels = 0;
        for &crop in wanted {
            pixels += crop.region.pixels();
            if pixels > MAX_CROP_PIXELS {
                break;
            }
            if let Some(image) = images.image(crop.camera) {
                let mut excerpt = Excerpt::default();
                excerpt.copy(&image, crop.region, 1);
                self.crops.push((crop, excerpt));
            }
        }
        Ok(())
    }
}

impl Shown {
    /// The page describes the images as they are configured.
    fn check(&self, name: CameraName, image: &Image) -> Result<(), String> {
        let shape = image.shape();
        let is_expected = (shape.width(), shape.height(), shape.format())
            == (self.width, self.height, self.format);
        is_expected.then_some(()).ok_or_else(|| {
            format!(
                "an image of {name} has {} x {} pixels in {} instead of {} x {} in {}",
                shape.width(),
                shape.height(),
                shape.format(),
                self.width,
                self.height,
                self.format,
            )
        })
    }
}

fn text_of(panic: &(dyn Any + Send)) -> &str {
    let text = panic.downcast_ref::<String>().map(String::as_str);
    text.or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("unknown")
}
