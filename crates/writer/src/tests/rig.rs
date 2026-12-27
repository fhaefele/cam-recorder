//! A session with simulated cameras, real image memory and real files.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, iter,
    num::{NonZeroU32, NonZeroU64, NonZeroUsize},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

use cam_recorder_config::{CameraReadback, DeclaredSession, Readback};
use cam_recorder_events::{
    Decision, DeviceNanos, EventId, Fault, FaultEvidence, HostNanos, RequestSource, SegmentRef,
    WriterFailure,
};
use cam_recorder_images::{CameraPool, ImagePool, ImageShape, SlotLayout};
use cam_recorder_model::{CameraName, PixelFormat, SegmentWindow};
use cam_recorder_output::{RunDirectory, SegmentReservation};
use cam_recorder_segments::*;
use cam_recorder_timing::{
    BoundaryReading, CameraDeliveries, CameraTiming, CaptureId, FrameRate, PulseReading, PulseRun,
    QuietBoundary,
};

use crate::{
    CapturedImage, Publication, SessionRecord, UnstorableSession, Written,
    probe::{Probe, Production},
    store::write_segment_with,
};

pub const PERIOD_NS: u64 = 8_000_000;
/// The host clock at the first pulse.
const HOST_START_NS: u64 = 4_000_000_000_000;
const CAPTURE: CaptureId = CaptureId(1);
/// From a pulse until its frame is received.
const FRAME_NS: u64 = 5_000_000;
const TRANSFER_START_NS: u64 = 5_000_000_000_000;

/// The cameras and settings of a session.
#[derive(Clone, Debug)]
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
    /// Many tiny images.
    pub fn long(post: u32) -> Self {
        Self {
            cameras: vec![(CameraName::Camera1, 16, 4), (CameraName::Camera3, 16, 4)],
            post,
            capacity: 1,
            ..Self::small()
        }
    }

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

    /// The session file.
    pub fn toml(&self) -> String {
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

const EXPOSURE_US: f64 = 1498.5;

/// The cameras report values that differ a little from the requested ones.
pub fn session_record(toml: &str, exposure_us: f64) -> Result<SessionRecord, UnstorableSession> {
    let declared = DeclaredSession::parse(toml.as_bytes()).unwrap();
    let requested = declared.with_directory(Path::new("/srv/takes")).unwrap();
    let settings = requested.settings();
    let pixel_format = settings.pixel_format;
    let cameras = settings.cameras.iter().map(|(&name, camera)| {
        let mut settings = camera.settings.clone();
        settings.gain_db = 0.24 + name as u8 as f64 / 1000.0;
        settings.exposure_time_us = exposure_us;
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
    SessionRecord::new(3, requested, applied)
}

/// What a camera delivers for a group.
#[derive(Clone, Debug)]
pub enum Delivered {
    Image,
    /// The frame has this number instead of the expected one.
    Numbered(u64),
    Lost(Damage),
    /// The driver does not know when the lost frame was transferred.
    Untimed(Damage, Option<DeviceNanos>),
    /// Nothing but the damage is known about the lost frame.
    Unknown(Damage),
    /// No frame at all, which ends the capture.
    Nothing,
}

/// The number of the first frame that can be recorded.
pub fn first_frame_id(camera: CameraName) -> u64 {
    1000 * (1 + camera as u64)
}

pub fn damage(kind: DamageKind) -> Damage {
    Damage {
        kind,
        error_code: Some(-31),
        error_description: Some("Übertragung gestört".into()),
    }
}

pub type Images = Box<dyn Fn(u64, CameraName, ImageShape, &mut Vec<u8>)>;

pub struct Rig {
    pub setup: Setup,
    pub session: Arc<SessionRecord>,
    pub selector: Selector<CapturedImage>,
    pub pool: ImagePool,
    camera_side: CameraPool,
    run: RunDirectory,
    /// Makes images as a camera delivers them.
    images: Images,
    /// Counted from the first group that can be recorded.
    next_group: i64,
    /// Frame Triggers so far.
    pulses: u64,
    /// How many of them each camera answered.
    answered: Vec<u64>,
    /// The host clock when something was received or decided last.
    pub clock: u64,
    /// Groups that arrive between a request and its commitment.
    pub queued: u32,
    /// Of the writer.
    pub threads: NonZeroUsize,
    _directory: tempfile::TempDir,
}

impl Rig {
    pub fn new(setup: Setup) -> Self {
        Self::in_directory(setup, tempfile::tempdir().unwrap())
    }

    pub fn in_directory(setup: Setup, directory: tempfile::TempDir) -> Self {
        let session = session_record(&setup.toml(), EXPOSURE_US).unwrap();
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
        let ids = setup.cameras.iter();
        let ids = ids.map(|(camera, ..)| hardware_id(*camera));
        let capacity = NonZeroU64::new(setup.capacity.into()).unwrap();
        let rate = FrameRate::from_hz(1e9 / PERIOD_NS as f64).unwrap();
        let timing = CameraTiming::new(EXPOSURE_US, 3000.0).unwrap();
        let start = AcquisitionStart {
            capture: CAPTURE,
            window: SegmentWindow::new(setup.pre, setup.post).unwrap(),
            frame_rate: rate,
            cameras: vec![timing; setup.cameras.len()],
            baseline: counts(0, &vec![0; setup.cameras.len()]),
            baseline_read: HostNanos(HOST_START_NS),
        };
        let armed = HostNanos(HOST_START_NS);
        let selector = Selector::new(ids.collect(), capacity, false, armed, start);
        let settling = PulseRun::settling_groups(rate) as i64;
        let root = fs::canonicalize(directory.path()).unwrap();
        let created = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        Self {
            selector: selector.unwrap(),
            run: RunDirectory::create(&root.join("takes"), created).unwrap(),
            session: Arc::new(session),
            pool,
            camera_side,
            images: Box::new(distinct_samples),
            next_group: -settling,
            pulses: 0,
            answered: vec![0; setup.cameras.len()],
            clock: HOST_START_NS,
            queued: 0,
            threads: NonZeroUsize::new(8).unwrap(),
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
        let index = self.next_group;
        self.next_group += 1;
        self.camera_side
            .add_grant(self.pool.grant().unwrap())
            .unwrap();
        let slot = self.camera_side.begin().unwrap();
        let mut delivered = Vec::new();
        for image in slot.images() {
            if let Delivered::Image | Delivered::Numbered(_) = deliver(image.camera()) {
                let index = index.cast_unsigned();
                (self.images)(index, image.camera(), image.shape(), &mut delivered);
                image.fill(&delivered).unwrap();
            }
        }
        let lease = self.pool.accept(slot.finish()).unwrap();
        let elapsed = self.pulses * PERIOD_NS;
        self.pulses += 1;
        self.clock = self.clock.max(HOST_START_NS + elapsed + FRAME_NS);
        let received = self.now().0;
        let cameras = self.setup.cameras.iter().zip(0..);
        let frames = cameras.map(|(&(camera, ..), place)| {
            let expected = first_frame_id(camera).cast_signed() + index;
            let expected = expected.try_into().unwrap();
            let transferred = Some(DeviceNanos(TRANSFER_START_NS + elapsed + place * 7));
            let received = HostNanos(received + place * 11);
            let image = |frame_id| Frame {
                frame_id,
                timestamp_ns: transferred,
                received_ns: received,
                image: CapturedImage {
                    image: lease.camera_image(camera).unwrap(),
                    acquisition_latency_ns: 70 + self.pulses + place,
                },
            };
            let failed = |damage, timestamp_ns| FailedFrame {
                frame_id: Some(expected),
                timestamp_ns,
                received_ns: Some(received),
                damage,
            };
            Some(match deliver(camera) {
                Delivered::Image => Ok(image(expected)),
                Delivered::Numbered(number) => Ok(image(number)),
                Delivered::Lost(damage) => Err(failed(damage, transferred)),
                Delivered::Untimed(damage, time) => Err(failed(damage, time)),
                Delivered::Unknown(damage) => Err(FailedFrame {
                    frame_id: None,
                    timestamp_ns: None,
                    received_ns: None,
                    damage,
                }),
                Delivered::Nothing => return None,
            })
        });
        let frames: Vec<_> = frames.collect();
        for (answered, frame) in self.answered.iter_mut().zip(&frames) {
            *answered += u64::from(frame.is_some());
        }
        let group = Group {
            capture: CAPTURE,
            frames,
        };
        // Its faults also speak from the outcome of the segment.
        let _ = self.selector.observe(group).unwrap();
        self.read_pulses();
    }

    /// Reads the counter just before the next pulse, which proves that all
    /// frames so far belong to their Frame Trigger.
    fn read_pulses(&mut self) {
        let now = HostNanos(HOST_START_NS + self.pulses * PERIOD_NS - 1000);
        let reading = PulseReading {
            capture: CAPTURE,
            pulse_count: self.pulses % 65_536,
            began: now,
            ended: now,
        };
        self.selector.read_pulses(reading).unwrap();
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
        self.groups(self.queued);
        let stem = format!("take-{:06}", self.selector.next_recording_number());
        let reservation = self.run.reserve(&stem).unwrap();
        let path = reservation.path().to_str().unwrap().to_owned();
        let commitment = Commitment {
            boundary_group: self.selector.boundary().unwrap().group.clone(),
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
            matches!(decision, Ok(Decision::Accepted { .. })),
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

    /// Finds out that something was wrong since the group `first`.
    pub fn fault(&mut self, reason: &str, first: u64) {
        let fault = Fault {
            reason: reason.into(),
            evidence: FaultEvidence::AcquisitionError {
                error_type: cam_recorder_events::ErrorType::Acquisition,
            },
        };
        let is_new = self.selector.fault(CAPTURE, fault, first, AfterFault::Stop);
        assert!(is_new.unwrap());
    }

    /// Ends an open capture early.
    pub fn stop_capture(&mut self) {
        self.stop_capture_because("the cable was pulled out");
    }

    pub fn stop_capture_because(&mut self, reason: &str) {
        self.fault(reason, self.selector.received_groups());
        self.end();
    }

    /// Stops the pulses. The counts of the end prove the groups so far.
    pub fn end(&mut self) {
        let now = HostNanos(HOST_START_NS + self.pulses * PERIOD_NS - 1000);
        self.selector.stop_generator(now, || ());
        let end = counts(self.pulses, &self.answered);
        let read = HostNanos(now.0 + 2 * PERIOD_NS);
        self.selector.end_acquisition(Ok(end), read).unwrap();
    }

    /// A valid segment.
    pub fn record(&mut self) -> (SegmentReservation, Handoff<CapturedImage>) {
        self.arm();
        let reservation = self.trigger();
        self.groups(self.setup.post);
        (reservation, self.selector.hand_over().unwrap())
    }

    /// The capture ends `groups` after the trigger.
    pub fn record_stopped(
        &mut self,
        groups: u32,
        reason: &str,
    ) -> (SegmentReservation, Handoff<CapturedImage>) {
        self.arm();
        let reservation = self.trigger();
        self.groups(groups);
        self.stop_capture_because(reason);
        (reservation, self.selector.hand_over().unwrap())
    }

    /// Lets the first camera lose every frame after the trigger.
    pub fn record_losses(&mut self) -> (SegmentReservation, Handoff<CapturedImage>) {
        self.arm();
        let reservation = self.trigger();
        let first = self.setup.cameras[0].0;
        for _ in 0..self.setup.post {
            self.group(|camera| match camera == first {
                true => Delivered::Lost(damage(DamageKind::Corrupt)),
                false => Delivered::Image,
            });
        }
        (reservation, self.selector.hand_over().unwrap())
    }

    /// Finds out that something was wrong with a written recording, and lets it
    /// say so.
    pub fn rewrite(&mut self, slot: Slot, written: Written, reason: &str) -> (Slot, Written) {
        self.fault(reason, 0);
        match self.selector.clear_for_publication(slot, written.outcome()) {
            Err(NotCleared::Changed { slot, outcome }) => (slot, written.rewrite(outcome).unwrap()),
            other => panic!("{other:?}"),
        }
    }

    /// Stores a valid segment while `probe` interferes.
    pub fn store_with(&mut self, probe: Arc<dyn Probe>) -> Publication {
        let (reservation, handoff) = self.record();
        self.store_handoff(reservation, handoff, probe)
    }

    /// Stores the segment whose capture has ended.
    pub fn store_ended(&mut self, reservation: SegmentReservation) -> Publication {
        let handoff = self.selector.hand_over().unwrap();
        self.store_handoff(reservation, handoff, Arc::new(Production))
    }

    /// What a session does with a segment.
    pub fn store_handoff(
        &mut self,
        reservation: SegmentReservation,
        handoff: Handoff<CapturedImage>,
        probe: Arc<dyn Probe>,
    ) -> Publication {
        let Handoff {
            slot,
            segment,
            provisional_outcome,
        } = handoff;
        let session = Arc::clone(&self.session);
        let written = write_segment_with(
            reservation,
            segment,
            provisional_outcome,
            session,
            self.threads,
            probe,
        );
        self.publish(slot, written)
    }

    /// The part of [`store_handoff`](Self::store_handoff) that takes long.
    pub fn write(
        &self,
        reservation: SegmentReservation,
        handoff: Handoff<CapturedImage>,
    ) -> (Slot, Written) {
        let session = Arc::clone(&self.session);
        let (segment, outcome) = (handoff.segment, handoff.provisional_outcome);
        let written = crate::write_segment(reservation, segment, outcome, session, self.threads);
        (handoff.slot, written.unwrap())
    }

    pub fn publish(
        &mut self,
        mut slot: Slot,
        mut written: Result<Written, WriterFailure>,
    ) -> Publication {
        loop {
            let recording = match written {
                Ok(recording) => recording,
                Err(failure) => {
                    self.selector.abandon(slot).unwrap();
                    return Publication::Failed(failure, cam_recorder_output::Published::No);
                }
            };
            match self
                .selector
                .clear_for_publication(slot, recording.outcome())
            {
                Ok(clearance) => {
                    let published = recording.publish(&clearance);
                    self.selector.release(clearance).unwrap();
                    return published.finish();
                }
                Err(NotCleared::Changed {
                    slot: same,
                    outcome,
                }) => {
                    slot = same;
                    written = recording.rewrite(outcome);
                }
                Err(NotCleared::Unknown(slot)) => panic!("{slot:?} was never handed over"),
            }
        }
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

fn counts(pulses: u64, answered: &[u64]) -> QuietBoundary {
    let answered = answered.iter();
    let cameras = answered.map(|&received| CameraDeliveries {
        received,
        queued: 0,
    });
    let reading = BoundaryReading {
        capture: CAPTURE,
        pulse_count: pulses % 65_536,
        cameras: cameras.collect(),
    };
    QuietBoundary::settled(&reading, reading.clone()).unwrap()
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
    let place =
        group.wrapping_mul(1_000_003) + camera as u64 * 7919 + row as u64 * 257 + column as u64;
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
