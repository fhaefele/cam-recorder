//! The thread that turns borrowed images into pictures.

use crate::{
    board::{Board, Comparison, Crop, End, Frame, Sent},
    configuration::Shown,
    focus::live::{Pending, SCRATCH_BYTES, Sampler},
    handover::Handover,
    limits::{Counted, Memory, ProcessorShare},
    picture::{Excerpt, Picture, Region},
};
use cam_recorder_config::Settings;
use cam_recorder_display::Settings as Display;
use cam_recorder_images::{Image, ImageLease};
use cam_recorder_model::CameraName;
use std::{
    any::Any,
    collections::BTreeMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    time::{Duration, Instant},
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
    share: ProcessorShare,
    pub(crate) memory: Memory,
}

impl ImageThread {
    pub(crate) fn new(settings: &Settings, board: Arc<Board>, handover: Arc<Handover>) -> Self {
        let limits = &settings.preview;
        // A later acquisition may need the largest crop. Files from all
        // generations, including ones still being sent, share the same limit.
        // A larger selection can briefly need both the old and new buffers.
        let working = MAX_CROP_PIXELS as u64 * WORKING_BYTES_PER_PIXEL + 2 * SCRATCH_BYTES;
        let limit = u64::from(limits.worker_memory_mib) << 20;
        Self {
            board,
            handover,
            share: ProcessorShare::new(limits.worker_cpu_percent),
            memory: Memory::new(limit.saturating_sub(working)),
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
        let mut focus = Sampler::default();
        let mut previous = None;
        loop {
            self.handover.want_nothing();
            if !self.board.wait_for_demand() {
                return Ok(());
            }
            let Some(group) = self.handover.take(|| self.board.is_stopping()) else {
                return Ok(());
            };
            let generation = group.generation;
            let Some((config, wanted, selection)) = self.board.for_images(generation) else {
                continue;
            };
            let work = self.share.start();
            if previous != Some(generation) {
                excerpts = Excerpts::default();
                focus = Sampler::default();
                previous = Some(generation);
            }
            let since = group.since;
            let capture_rate_hz = group.capture_rate_hz;
            excerpts.copy(group.images(), &config.cameras, &wanted, || {
                self.board.is_stopping()
            })?;
            let patch = focus.copy(selection, group.images(), since);
            drop(group);
            let (display_version, low_bandwidth, settings) = self.board.settings();
            let encoding = Instant::now();
            match self.pictures(&excerpts, &settings, low_bandwidth) {
                Some((cameras, crops)) => self.board.publish_measured(
                    Frame {
                        encode: encoding.elapsed(),
                        generation,
                        since,
                        capture_rate_hz,
                        display_version,
                        cameras,
                        crops,
                        loupe: patch.as_ref().and_then(|p| self.loupe(p, &settings)),
                    },
                    patch.map(Pending::measure),
                ),
                None if self.board.is_stopping() => return Ok(()),
                None => {
                    self.handover.count_dropped();
                    self.board.pause(MEMORY_PAUSE);
                }
            }
            self.board.pause(self.share.rest(&work));
        }
    }

    fn can_encode(&self, pixels: usize) -> bool {
        let bytes = file_limit(pixels);
        !self.board.is_stopping() && self.memory.has_room(bytes)
    }

    /// Encode last, using the same working space as a crop. Omit the
    /// loupe alone if clients still hold too many files.
    fn loupe(
        &self,
        patch: &Pending<'_>,
        settings: &BTreeMap<CameraName, Display>,
    ) -> Option<(Region, Arc<Counted>)> {
        let region = patch.region();
        if !self.can_encode(region.pixels()) {
            return None;
        }
        let display = settings.get(&patch.camera).copied().unwrap_or_default();
        // Leave fine detail visible beside the highlighted overview.
        let file = patch.loupe(&display.without_peaking());
        self.memory
            .has_room(file.len())
            .then(|| (region, Arc::new(self.memory.count(file))))
    }

    /// Nothing on stop or if browsers hold too many pictures.
    fn pictures(
        &self,
        excerpts: &Excerpts,
        settings: &BTreeMap<CameraName, Display>,
        low_bandwidth: bool,
    ) -> Option<Pictures> {
        let make = |camera: &CameraName, excerpt: &Excerpt, whole| {
            if !self.can_encode(excerpt.pixels()) {
                return None;
            }
            let settings = settings.get(camera).copied().unwrap_or_default();
            let Picture {
                region,
                step,
                analysis,
                file,
            } = excerpt.picture(&settings, whole, low_bandwidth);
            let file = Arc::new(self.memory.count(file));
            Some(Sent {
                region,
                step,
                analysis,
                file,
                comparison: Comparison::NotRequested,
            })
        };
        let whole = excerpts.cameras.iter();
        let whole: Option<BTreeMap<_, _>> = whole
            .map(|(camera, excerpt)| Some((*camera, make(camera, excerpt, true)?)))
            .collect();
        // A page whose part is missing here gets the next images.
        let crops = excerpts.crops.iter();
        let crops =
            crops.filter_map(|(crop, excerpt)| Some((*crop, make(&crop.camera, excerpt, false)?)));
        let mut pictures = (whole?, crops.collect());
        self.compare(excerpts, settings, &mut pictures);
        Some(pictures)
    }

    /// The ordinary pictures come first. Use the same copied samples and
    /// CPU allowance, and leave room for another regular group.
    fn compare(
        &self,
        excerpts: &Excerpts,
        settings: &BTreeMap<CameraName, Display>,
        (whole, crops): &mut Pictures,
    ) {
        let wanted = self.board.comparisons();
        if wanted.is_empty() {
            return;
        }
        let reserve: usize = excerpts
            .cameras
            .values()
            .chain(excerpts.crops.iter().map(|(_, excerpt)| excerpt))
            .map(|excerpt| file_limit(excerpt.pixels()))
            .sum();
        let render = |name, crop, excerpt: &Excerpt, sent: &mut Sent| {
            if !wanted.contains(&(name, crop)) || self.board.is_stopping() {
                return;
            }
            let display = settings.get(&name).copied().unwrap_or_default();
            let plain = display.without_peaking();
            if plain == display {
                return;
            }
            sent.comparison = if self.memory.has_room(reserve + file_limit(excerpt.pixels())) {
                // Reuse the regular histogram. Even a reduced comparison is lossless.
                let picture = excerpt.picture(&plain, false, false);
                Comparison::Ready(Arc::new(self.memory.count(picture.file)))
            } else {
                Comparison::Unavailable
            };
        };
        for (&name, sent) in whole {
            render(name, None, &excerpts.cameras[&name], sent);
        }
        for (crop, sent) in crops {
            if let Some((_, excerpt)) = excerpts.crops.iter().find(|(made, _)| made == crop) {
                render(crop.camera, Some(*crop), excerpt, sent);
            }
        }
    }
}

fn file_limit(pixels: usize) -> usize {
    (pixels as f64 * FILE_BYTES_PER_PIXEL) as usize + FILE_OVERHEAD_BYTES
}

type Pictures = (BTreeMap<CameraName, Sent>, Vec<(Crop, Sent)>);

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
        configuration::Configuration,
        handover,
        simulation::{Cameras, settings},
        status,
    };
    use cam_recorder_model::PixelFormat;

    fn board(settings: &Settings) -> Arc<Board> {
        let config = Configuration::new(settings, &settings.preview);
        Arc::new(Board::new(status::channel().1, config))
    }

    #[test]
    fn a_panic_ends_the_preview_and_gives_the_images_back() {
        let settings = settings(&[(1, 16, 8, 0), (2, 16, 8, 0)], PixelFormat::Mono8, 200, "");
        let cameras = Cameras::new(&settings, 1);
        let (mut feed, handover) = handover::channel(Duration::from_millis(1));
        let images = ImageThread::new(&settings, board(&settings), handover);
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
        let board = board(&settings);
        let images = ImageThread::new(&settings, board, handover::channel(Duration::ZERO).1);
        let mut excerpts = Excerpts::default();
        let copied_one = std::cell::Cell::new(false);
        excerpts
            .copy(
                &group,
                &images.board.page(|page| Arc::clone(&page.config)).cameras,
                &[],
                || copied_one.replace(true),
            )
            .unwrap();
        assert_eq!(excerpts.cameras.len(), 1);
        images.board.end(End::Session(None));
        assert!(
            images
                .pictures(&excerpts, &BTreeMap::new(), false)
                .is_none()
        );
    }

    #[test]
    fn the_loupe_uses_the_measured_native_pixels_after_releasing_the_camera_slot() {
        use crate::focus::live::{Comparisons, Selection};

        for format in PixelFormat::ALL {
            let settings = settings(&[(1, 520, 16, 90)], format, 60, "max_width = 16");
            let source = Cameras::new(&settings, 1);
            let mut worker = ImageThread::new(
                &settings,
                board(&settings),
                handover::channel(Duration::ZERO).1,
            );
            let name = CameraName::Camera1;
            let area = Region {
                x: 1,
                y: 3,
                width: 517,
                height: 8,
            };
            let choice = worker.board.page(|page| {
                Comparisons::default()
                    .change(
                        Selection::default(),
                        name,
                        &page.config.cameras[&name],
                        Some(area),
                        false,
                    )
                    .unwrap()
            });
            let sample = |x: usize, y: usize| (x + 521 * y) as u16 & format.max_sample();
            let group = source.group(|_, x, y| sample(x, y)).unwrap();
            let mut sampler = Sampler::default();
            let patch = sampler
                .copy(choice, &group, std::time::Instant::now())
                .unwrap();
            drop(group);
            // The one camera slot can already hold a different image.
            let _next = source.group(|_, _, _| 0).unwrap();
            let display = BTreeMap::new();
            let (region, file) = worker.loupe(&patch, &display).unwrap();
            assert_eq!(
                region,
                Region {
                    x: 3,
                    width: 512,
                    ..area
                }
            );
            let bytes: &[u8] = file.as_ref().as_ref();
            assert!(worker.memory.used() >= bytes.len() as u64);
            let mut reader = png::Decoder::new(std::io::Cursor::new(bytes))
                .read_info()
                .unwrap();
            let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
            let info = reader.next_frame(&mut pixels).unwrap();
            assert_eq!((info.width, info.height), (512, 8));
            assert_eq!(info.buffer_size(), 512 * 8 * format.bytes_per_sample());
            for (i, code) in pixels.chunks_exact(format.bytes_per_sample()).enumerate() {
                let expected = sample(3 + i % 512, 3 + i / 512);
                if format == PixelFormat::Mono8 {
                    assert_eq!(code, [expected as u8]);
                } else {
                    assert_eq!(
                        code,
                        (expected << (16 - format.significant_bits())).to_be_bytes()
                    );
                }
            }
            drop(file);
            assert_eq!(worker.memory.used(), 0);
            worker.memory = Memory::new(0);
            assert!(worker.loupe(&patch, &display).is_none());
        }
    }

    #[test]
    fn only_a_waiting_page_can_spend_spare_memory_on_a_comparison() {
        use crate::{board::Wish, configuration::Generation, presentation::Edit};

        let settings = settings(&[(1, 16, 8, 0)], PixelFormat::Mono8, 200, "");
        let cameras = Cameras::new(&settings, 1);
        let board = board(&settings);
        let mut images = ImageThread::new(
            &settings,
            Arc::clone(&board),
            handover::channel(Duration::ZERO).1,
        );
        let mut excerpts = Excerpts::default();
        excerpts
            .copy(
                &cameras.group(|_, _, _| 7).unwrap(),
                &board.page(|page| Arc::clone(&page.config)).cameras,
                &[],
                || false,
            )
            .unwrap();

        let camera = CameraName::Camera1;
        let generation = Generation::INITIAL;
        let edit = Edit {
            generation,
            credentials: None,
        };
        let peaking = Display::from_json(r#"{"edges":true}"#).unwrap();
        board
            .set_display(edit, camera, Default::default(), peaking)
            .unwrap();
        let (version, _, display) = board.settings();
        let regular = images.pictures(&excerpts, &display, false).unwrap();
        assert!(matches!(
            regular.0[&camera].comparison,
            Comparison::NotRequested
        ));
        drop(regular);

        let page = board.enter("viewer").unwrap();
        let wish = Wish {
            status_only: false,
            independent: false,
            generation,
            seen: 0,
            version,
            crop: None,
            compare: Some(camera),
        };
        page.wait(&wish, Duration::ZERO);
        let both = images.pictures(&excerpts, &display, false).unwrap();
        assert!(matches!(both.0[&camera].comparison, Comparison::Ready(_)));
        drop(both);
        assert_eq!(images.memory.used(), 0);

        let limit = file_limit(excerpts.cameras[&camera].pixels()) as u64;
        images.memory = Memory::new(2 * limit);
        let regular = images.pictures(&excerpts, &display, false).unwrap();
        assert!(matches!(
            regular.0[&camera].comparison,
            Comparison::Unavailable
        ));
        assert!(images.memory.has_room(limit as usize));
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
        let board = board(&settings);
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
        let board = board(&settings);
        let images = ImageThread::new(&settings, board, handover::channel(Duration::ZERO).1);
        // Two groups with the largest pictures there can be.
        let pixels = MAX_CROP_PIXELS + 2 * 1920 * 1080 + 512 * 512;
        let bytes = 2.0 * pixels as f64 * FILE_BYTES_PER_PIXEL;
        assert!(images.memory.has_room(bytes as usize));
    }
}
