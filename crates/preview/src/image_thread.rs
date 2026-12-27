//! The thread that turns borrowed images into pictures.

use crate::{
    board::{Board, Crop, End, Frame, Sent},
    handover::Handover,
    limits::{Memory, ProcessorShare},
    picture::{Excerpt, Picture, Region, step},
};
use cam_recorder_config::{Preview as Limits, Settings};
use cam_recorder_display::Settings as Display;
use cam_recorder_images::{Image, ImageLease};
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
    pub(crate) memory: Memory,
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
        self.guard(|| self.show_images());
    }

    fn guard(&self, work: impl FnOnce() -> Result<(), String>) {
        // Nothing of this thread is used after a panic, and what it shares is
        // complete whenever something can panic.
        let result = catch_unwind(AssertUnwindSafe(work));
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
            excerpts.copy(
                group.images(),
                &self.cameras,
                &self.board.wanted_crops(),
                || self.board.is_stopping(),
            )?;
            drop(group);
            let (display_version, settings) = self.board.settings();
            match self.pictures(&excerpts, &settings) {
                Some((cameras, crops)) => self.board.publish(Frame {
                    since,
                    display_version,
                    cameras,
                    crops,
                }),
                None if self.board.is_stopping() => return Ok(()),
                None => {
                    self.handover.count_dropped();
                    self.board.pause(MEMORY_PAUSE);
                }
            }
            self.board.pause(self.share.rest(&work));
        }
    }

    /// Nothing on stop or if browsers hold too many pictures.
    fn pictures(
        &self,
        excerpts: &Excerpts,
        settings: &BTreeMap<CameraName, Display>,
    ) -> Option<Pictures> {
        let make = |camera: &CameraName, excerpt: &Excerpt| {
            let pixels = excerpt.pixels() as f64;
            let bytes = (pixels * FILE_BYTES_PER_PIXEL) as usize + FILE_OVERHEAD_BYTES;
            if self.board.is_stopping() || !self.memory.has_room(bytes) {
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
        images: &ImageLease,
        cameras: &BTreeMap<CameraName, Shown>,
        wanted: &[Crop],
        is_stopping: impl Fn() -> bool,
    ) -> Result<(), String> {
        self.cameras
            .retain(|&camera, _| images.cameras().contains(&camera));
        for (&name, camera) in cameras.iter().take_while(|_| !is_stopping()) {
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
        for &crop in wanted.iter().take_while(|_| !is_stopping()) {
            let Some(image) = images.image(crop.camera) else {
                continue;
            };
            pixels += crop.region.pixels();
            if pixels > MAX_CROP_PIXELS {
                break;
            }
            let mut excerpt = Excerpt::default();
            excerpt.copy(&image, crop.region, 1);
            self.crops.push((crop, excerpt));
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

/// Without unwinding a panic of the preview would end the recorder.
#[cfg(not(panic = "unwind"))]
compile_error!("the preview needs panic = \"unwind\"");

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        handover,
        simulation::{Cameras, settings},
        status,
    };

    #[test]
    fn a_panic_ends_the_preview_and_gives_the_images_back() {
        let settings = settings(&[(1, 16, 8, 0), (2, 16, 8, 0)], PixelFormat::Mono8, 200, "");
        let cameras = Cameras::new(&settings, 1);
        let (_reporter, reports) = status::channel();
        let (mut feed, handover) = handover::channel(Duration::from_millis(1));
        let images = ImageThread::new(&settings, Arc::new(Board::new(reports)), handover);
        assert_eq!(feed.take_failure(), None);

        std::thread::scope(|scope| {
            scope.spawn(|| {
                images.guard(|| {
                    let _group = images.handover.take(|| false);
                    panic!("expected by a test")
                })
            });
            let group = cameras.group(|_, _, _| 7).unwrap();
            while images.board.page(|page| page.end.is_none()) {
                feed.offer(&group);
            }
        });
        // The recorder releases what came back, so that takes a call of it.
        assert!(feed.withdraw());
        assert_eq!(cameras.pool.usage().retained, 0);
        feed.offer(&cameras.group(|_, _, _| 8).expect("the only slot is free"));
        assert_eq!(cameras.pool.usage().retained, 0);
        let failure = feed.take_failure().unwrap().message;
        assert_eq!(
            failure,
            "preview stopped: internal error: expected by a test"
        );
        assert_eq!(feed.take_failure(), None);
    }

    #[test]
    fn a_stop_skips_pictures_still_to_make() {
        let settings = settings(&[(1, 16, 8, 0), (2, 16, 8, 0)], PixelFormat::Mono8, 200, "");
        let cameras = Cameras::new(&settings, 1);
        let group = cameras.group(|_, _, _| 7).unwrap();
        let (_reporter, reports) = status::channel();
        let board = Arc::new(Board::new(reports));
        let images = ImageThread::new(&settings, board, handover::channel(Duration::ZERO).1);
        let mut excerpts = Excerpts::default();
        let copied_one = std::cell::Cell::new(false);
        excerpts
            .copy(&group, &images.cameras, &[], || copied_one.replace(true))
            .unwrap();
        assert_eq!(excerpts.cameras.len(), 1);
        images.board.end(End::Session(None));
        assert!(images.pictures(&excerpts, &BTreeMap::new()).is_none());
    }

    #[test]
    fn an_absent_camera_costs_no_crop_pixels() {
        let settings = settings(&[(2, 16, 8, 0), (3, 16, 8, 0)], PixelFormat::Mono8, 200, "");
        let cameras = Cameras::new(&settings, 1);
        let group = cameras.group(|_, _, _| 7).unwrap();
        let wanted = [
            Crop {
                camera: CameraName::Camera1,
                region: Region::whole(3840, 2160),
            },
            Crop {
                camera: CameraName::Camera2,
                region: Region::whole(16, 8),
            },
        ];
        let mut excerpts = Excerpts::default();
        excerpts
            .copy(&group, &BTreeMap::new(), &wanted, || false)
            .unwrap();
        assert_eq!(excerpts.crops.len(), 1);
        assert_eq!(excerpts.crops[0].0, wanted[1]);
    }

    #[test]
    fn the_image_thread_limits_its_measured_processor_share() {
        use rustix::time::{ClockId, clock_gettime};
        use std::time::Instant;

        let preview = "worker_cpu_percent = 25";
        let settings = settings(
            &[(1, 16, 8, 0), (2, 16, 8, 0)],
            PixelFormat::Mono8,
            200,
            preview,
        );
        let (_reporter, reports) = status::channel();
        let board = Arc::new(Board::new(reports));
        let images = ImageThread::new(&settings, board, handover::channel(Duration::ZERO).1);

        // Measure the work in processor time. Waiting to be scheduled already
        // counts towards the required rest on a busy machine.
        let cpu = || Duration::try_from(clock_gettime(ClockId::ThreadCPUTime)).unwrap();
        let start = Instant::now();
        let before = cpu();
        let work = images.share.start();
        let busy = Duration::from_millis(5);
        let until = cpu() + busy;
        while cpu() < until {
            std::hint::spin_loop();
        }
        let rest = images.share.rest(&work);
        assert!(rest <= (cpu() - before) * 4);
        images.board.pause(rest);
        assert!(start.elapsed() >= busy * 4);
    }

    #[test]
    fn files_have_room_beside_the_working_memory() {
        let preview = "max_width = 1920\nmax_height = 1080\nworker_memory_mib = 256";
        let cameras = [(1, 8192, 8192, 0), (2, 8192, 8192, 0)];
        let settings = settings(&cameras, PixelFormat::Mono12, 5, preview);
        let (_reporter, reports) = status::channel();
        let board = Arc::new(Board::new(reports));
        let images = ImageThread::new(&settings, board, handover::channel(Duration::ZERO).1);
        // Two groups with the largest pictures there can be.
        let pixels = MAX_CROP_PIXELS + 2 * 1920 * 1080;
        let bytes = 2.0 * pixels as f64 * FILE_BYTES_PER_PIXEL;
        assert!(images.memory.has_room(bytes as usize));
    }
}
