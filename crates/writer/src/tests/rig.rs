//! A session with simulated cameras, real image memory and real files.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, iter,
    num::{NonZeroU32, NonZeroU64},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};

use cam_recorder_config::{CameraReadback, DeclaredSession, Readback};
use cam_recorder_events::{
    Decision, DeviceNanos, EventId, Fault, FaultEvidence, HostNanos, RequestSource, SegmentRef,
};
use cam_recorder_images::{CameraPool, ImagePool, ImageShape, SlotLayout};
use cam_recorder_model::{CameraName, PixelFormat};
use cam_recorder_output::{RunDirectory, SegmentReservation};
use cam_recorder_segments::*;

use crate::{
    CapturedImage, Publication, SessionRecord,
    probe::{Probe, Production},
    store::store_with,
};

pub const PERIOD_NS: u64 = 8_000_000;
const HOST_START_NS: u64 = 4_000_000_000_000;
const TRANSFER_START_NS: u64 = 5_000_000_000_000;

/// The cameras and settings of a session.
#[derive(Clone)]
pub struct Setup {
    /// Slot, width and height.
    pub cameras: Vec<(CameraName, u64, u64)>,
    pub format: PixelFormat,
    pub pre: u32,
    pub post: u32,
    pub capacity: u32,
    pub level: u8,
}

impl Setup {
    /// Two equal cameras with images of two chunks, the second one padded.
    pub fn small() -> Self {
        Self {
            cameras: vec![
                (CameraName::Camera1, 24, 260),
                (CameraName::Camera3, 24, 260),
            ],
            format: PixelFormat::Mono8,
            pre: 2,
            post: 3,
            capacity: 2,
            level: 4,
        }
    }

    pub fn with(format: PixelFormat) -> Self {
        Self {
            format,
            ..Self::small()
        }
    }

    fn toml(&self) -> String {
        let mut text = format!(
            "schema_version = 2\n\
             [hardware]\nboard_serial = \"SYN-BOARD\"\nframe_rate_hz = 125\npulse_width_us = 7\n\
             [camera]\npixel_format = \"{}\"\nexposure_time_us = 1500\ngain_db = 0.25\n\
             [recording]\ndirectory = \"/srv/takes\"\n\
             pre_trigger_frames = {}\npost_trigger_frames = {}\nrecording_capacity = {}\n\
             gzip_compression_level = {}\n",
            self.format, self.pre, self.post, self.capacity, self.level
        );
        for (camera, width, height) in &self.cameras {
            text += &format!(
                "[{camera}]\nhardware_id = \"{}\"\nroi = [16, 4, {width}, {height}]\n",
                hardware_id(*camera)
            );
        }
        text
    }
}

pub fn hardware_id(camera: CameraName) -> String {
    format!("SYN-{}", ["RED", "GREEN", "BLUE", "GREY"][camera as usize])
}

/// The cameras report values that differ a little from the requested ones.
fn session_record(setup: &Setup) -> SessionRecord {
    let declared = DeclaredSession::parse(setup.toml().as_bytes()).unwrap();
    let requested = declared.with_directory(Path::new("/srv/takes")).unwrap();
    let settings = requested.settings();
    let cameras = settings.cameras.iter().map(|(&name, camera)| {
        let mut settings = camera.settings.clone();
        settings.gain_db = 0.24 + name as u8 as f64 / 1000.0;
        settings.exposure_time_us = 1498.5;
        let pixel_format = setup.format;
        (
            camera.hardware_id.clone(),
            CameraReadback {
                pixel_format,
                settings,
            },
        )
    });
    let readback = Readback {
        frame_rate_hz: 125.0,
        pulse_width_us: 7.0,
        cameras: cameras.collect(),
    };
    let applied = requested.applied(&readback).unwrap();
    SessionRecord::new(3, requested, applied).unwrap()
}

/// What a camera delivers for a group.
#[derive(Clone)]
pub enum Delivered {
    Image,
    /// The frame has this number instead of the expected one.
    Numbered(u64),
    /// An image whose transfer time is not known.
    WithoutTransferTime,
    Lost(LostFrame),
}

pub fn lost(kind: LossKind, frame_id: Option<u64>) -> Delivered {
    Delivered::Lost(LostFrame {
        kind,
        frame_id,
        error_code: Some(-31),
        error_description: Some("Übertragung gestört".into()),
    })
}

pub type Images = Box<dyn Fn(u64, CameraName, ImageShape, &mut Vec<u8>)>;

pub struct Rig {
    pub setup: Setup,
    pub session: SessionRecord,
    pub selector: Selector<CapturedImage>,
    pub pool: ImagePool,
    camera_side: CameraPool,
    run: RunDirectory,
    /// Makes images as a camera delivers them.
    images: Images,
    next_group: u64,
    clock: u64,
    _directory: tempfile::TempDir,
}

impl Rig {
    pub fn new(setup: Setup) -> Self {
        Self::in_directory(setup, tempfile::tempdir().unwrap())
    }

    pub fn in_directory(setup: Setup, directory: tempfile::TempDir) -> Self {
        let session = session_record(&setup);
        let settings = session.applied.settings();
        let shapes: BTreeMap<_, _> = settings
            .cameras
            .iter()
            .map(|(&name, camera)| {
                let region = camera.settings.readout_region;
                (name, ImageShape::new(region, setup.format).unwrap())
            })
            .collect();
        let layout = SlotLayout::new(&shapes).unwrap();
        let slots = NonZeroU32::new(setup.capacity * (setup.pre + setup.post) + setup.pre + 2);
        let pool = ImagePool::allocate(layout, slots.unwrap(), 64 << 30).unwrap();
        let (recorder, camera) = UnixStream::pair().unwrap();
        pool.send_to(&recorder).unwrap();
        let camera_side = CameraPool::receive_from(&camera).unwrap();
        let windows = Windows {
            pre_trigger_frames: setup.pre,
            post_trigger_frames: NonZeroU32::new(setup.post).unwrap(),
        };
        let ids = setup
            .cameras
            .iter()
            .map(|(camera, ..)| hardware_id(*camera));
        let capacity = NonZeroU64::new(setup.capacity.into()).unwrap();
        let root = fs::canonicalize(directory.path()).unwrap();
        let start = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        Self {
            selector: Selector::new(ids.collect(), windows, capacity),
            run: RunDirectory::create(&root.join("takes"), start).unwrap(),
            session,
            pool,
            camera_side,
            images: Box::new(distinct_samples),
            next_group: 0,
            clock: HOST_START_NS,
            setup,
            _directory: directory,
        }
    }

    pub fn with_images(mut self, images: Images) -> Self {
        self.images = images;
        self
    }

    fn now(&mut self) -> HostNanos {
        self.clock += 1_000;
        HostNanos(self.clock)
    }

    /// One Frame Trigger. `deliver` says what each camera makes of it.
    pub fn group(&mut self, deliver: impl Fn(CameraName) -> Delivered) {
        self.unconfirmed_group(deliver);
        self.selector.confirm_groups(self.next_group);
    }

    pub fn unconfirmed_group(&mut self, deliver: impl Fn(CameraName) -> Delivered) {
        let index = self.next_group;
        self.next_group += 1;
        self.camera_side
            .add_grant(self.pool.grant().unwrap())
            .unwrap();
        let mut slot = self.camera_side.begin().unwrap();
        let mut delivered = Vec::new();
        for image in slot.images() {
            if !matches!(deliver(image.camera()), Delivered::Lost(_)) {
                (self.images)(index, image.camera(), image.shape(), &mut delivered);
                image.fill(&delivered).unwrap();
            }
        }
        let lease = self.pool.accept(slot.finish().unwrap()).unwrap();
        self.clock = self.clock.max(HOST_START_NS + index * PERIOD_NS);
        let received = self.now().0;
        let frames = self
            .setup
            .cameras
            .iter()
            .zip(0..)
            .map(|(&(camera, ..), place)| {
                let accepted = |number, has_time: bool| Delivery::Accepted {
                    frame_id: number,
                    image: CapturedImage {
                        lease: lease.clone(),
                        transferred_ns: has_time.then_some(DeviceNanos(
                            TRANSFER_START_NS + index * PERIOD_NS + place * 7,
                        )),
                        acquisition_latency_ns: 70 + index + place,
                    },
                };
                let number = 1000 * (1 + camera as u64) + index;
                Frame {
                    received_ns: HostNanos(received + place * 11),
                    delivery: match deliver(camera) {
                        Delivered::Image => accepted(number, true),
                        Delivered::Numbered(number) => accepted(number, true),
                        Delivered::WithoutTransferTime => accepted(number, false),
                        Delivered::Lost(lost) => Delivery::Lost(lost),
                    },
                }
            });
        let frames = frames.collect();
        self.selector.observe(Group { index, frames }).unwrap();
    }

    pub fn groups(&mut self, count: u32) {
        for _ in 0..count {
            self.group(|_| Delivered::Image);
        }
    }

    /// Fills the history up to the next request.
    pub fn arm(&mut self) {
        while self.selector.state() == State::Filling {
            self.groups(1);
        }
    }

    pub fn request(&mut self, source: RequestSource, input: &str) -> TriggerRequest {
        TriggerRequest {
            source,
            detected_ns: self.now(),
            configured_input: input.into(),
            began_while_filling: false,
            route: Some(Route {
                validated: true,
                details_json: r#"{"line":"GPO1"}"#.into(),
            }),
        }
    }

    /// Makes a request that has to be refused.
    pub fn refused(&mut self, request: TriggerRequest) {
        let now = self.now();
        let admission = self.selector.request(request, now);
        assert!(matches!(admission, Admission::Refused(_)), "{admission:?}");
    }

    /// Accepts a request and acknowledges it.
    pub fn trigger(&mut self) -> SegmentReservation {
        let request = self.request(RequestSource::Keyboard, "Ctrl+R");
        self.trigger_with(request, None)
    }

    pub fn trigger_with(
        &mut self,
        request: TriggerRequest,
        low_failure: Option<&str>,
    ) -> SegmentReservation {
        let now = self.now();
        let Admission::Admitted(ticket) = self.selector.request(request, now) else {
            panic!("the selector is not armed");
        };
        let stem = format!("take-{:06}", self.selector.next_recording_number());
        let reservation = self.run.reserve(&stem).unwrap();
        let path = reservation.path().to_str().unwrap().to_owned();
        let commitment = Commitment {
            boundary_group: self
                .selector
                .boundary()
                .map_or(0, |boundary| boundary.group),
            segment: SegmentRef {
                event_id: EventId::new(path).unwrap(),
                capture_acquisition_index: NonZeroU64::MIN,
                configuration_revision: self.session.revision,
            },
            decided_ns: self.now(),
            committed_ns: self.now(),
        };
        let decision = self.selector.commit(ticket, commitment);
        assert!(
            matches!(decision, Decision::Accepted { .. }),
            "{decision:?}"
        );
        let mut switch = |failure: Option<&str>| OutputSwitch {
            started_ns: self.now(),
            completed_ns: self.now(),
            failure: failure.map(str::to_owned),
        };
        let (high, low) = (switch(None), switch(low_failure));
        self.selector.acknowledged_high(high).unwrap();
        self.selector.acknowledged_low(low).unwrap();
        reservation
    }

    /// Ends an open capture early.
    pub fn stop_capture(&mut self) {
        let fault = Fault {
            reason: "the cable was pulled out".into(),
            evidence: FaultEvidence::AcquisitionError {
                error_type: cam_recorder_events::ErrorType::Acquisition,
            },
        };
        let group = self.next_group;
        self.selector
            .fault(fault, Extent::From { group }, AfterFault::Stop);
    }

    /// A valid segment.
    pub fn record(&mut self) -> (SegmentReservation, Handoff<CapturedImage>) {
        self.arm();
        let reservation = self.trigger();
        self.groups(self.setup.post);
        (reservation, self.selector.hand_over().unwrap())
    }

    /// Stores a valid segment while `probe` interferes.
    pub fn store_with(&mut self, probe: &dyn Probe) -> Publication {
        let (reservation, handoff) = self.record();
        let publication = store_with(reservation, handoff.segment, &self.session, probe);
        self.selector.release(handoff.slot);
        publication
    }

    /// Stores the segment whose capture has ended.
    pub fn store_ended(&mut self, reservation: SegmentReservation) -> Publication {
        let handoff = self.selector.hand_over().unwrap();
        let publication = store_with(reservation, handoff.segment, &self.session, &Production);
        self.selector.release(handoff.slot);
        publication
    }

    /// The names of all files of the run.
    pub fn files(&self) -> BTreeSet<String> {
        names(self.run.path())
    }

    pub fn shape(&self, camera: CameraName) -> ImageShape {
        let settings = self.session.applied.settings();
        let region = settings.cameras[&camera].settings.readout_region;
        ImageShape::new(region, self.setup.format).unwrap()
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.run.path().join(name)
    }

    /// The slots whose images are not released.
    pub fn retained(&self) -> u32 {
        self.pool.usage().retained
    }
}

pub fn names(directory: &Path) -> BTreeSet<String> {
    let entries = fs::read_dir(directory).unwrap();
    entries
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

/// The sample that has to be stored. Every place, camera and group has its own,
/// and all bits are used.
pub fn sample(
    group: u64,
    camera: CameraName,
    row: usize,
    column: usize,
    format: PixelFormat,
) -> u16 {
    let place = group * 1_000_003 + camera as u64 * 7919 + row as u64 * 257 + column as u64;
    (place.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 48) as u16 & format.max_sample()
}

fn distinct_samples(group: u64, camera: CameraName, shape: ImageShape, bytes: &mut Vec<u8>) {
    let unused = 16 - shape.format().significant_bits();
    bytes.clear();
    let places = (0..shape.height()).flat_map(|row| iter::repeat(row).zip(0..shape.width()));
    for (row, column) in places {
        let sample = sample(group, camera, row, column, shape.format());
        match shape.format() {
            PixelFormat::Mono8 => bytes.push(sample as u8),
            // Cameras deliver the samples in the high bits.
            _ => bytes.extend((sample << unused).to_le_bytes()),
        }
    }
}
