//! What a session needs, from the text of its file to the refusal.

use std::{
    collections::{BTreeMap, VecDeque},
    error::Error,
    io::{self, IoSliceMut},
    mem::MaybeUninit,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::Path,
    thread,
};

use cam_recorder_budget::{
    Available, Budget, CannotRecord, EstimateTooLarge, MeasureError, PoolTooLarge, ReplaceError,
    Shortage, System, replace_pool, slot_layout,
};
use cam_recorder_config::{DeclaredSession, Settings};
use cam_recorder_images::{
    AllocateError, BeginError, CameraPool, FilledSlot, FreeError, ImageLease, ImagePool,
};
use cam_recorder_model::CameraName;
use rustix::{
    fs::{FallocateFlags, fallocate},
    io::pwrite,
    net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg},
};

// The tests of the pool use the rest of it.
#[allow(dead_code)]
#[path = "../../images/tests/pool/system_calls.rs"]
mod system_calls;

/// Two cameras unless `more` adds others.
fn session(camera: &str, recording: &str, more: &str) -> Settings {
    let text = format!(
        "schema_version = 2\n\
         [hardware]\nboard_serial = \"b7\"\nframe_rate_hz = 100\npulse_width_us = 5\n\
         [camera]\n{camera}\n\
         [camera1]\nhardware_id = \"left\"\n\
         [camera2]\nhardware_id = \"right\"\n{more}\n\
         [recording]\ndirectory = \"/srv/takes\"\n{recording}\n"
    );
    let declared = DeclaredSession::parse(text.as_bytes()).unwrap();
    declared.settings().clone()
}

fn buffers(settings: &Settings, count: u64) -> BTreeMap<String, u64> {
    settings
        .cameras
        .values()
        .map(|camera| (camera.hardware_id.clone(), count))
        .collect()
}

fn budget(settings: &Settings) -> Budget {
    Budget::new(settings, &buffers(settings, 10)).unwrap()
}

#[test]
fn only_the_optional_worker_can_be_left_out() {
    let mut settings = two_cameras(2048);
    settings.recording.recording_capacity = 10_000;
    settings.preview.enabled = false;
    let alone = budget(&settings);
    let needed = u64::try_from(alone.peak_memory_bytes).unwrap();
    settings.preview.enabled = true;
    settings.preview.worker_memory_mib = 768;
    settings.preview.worker_cpu_percent = 200;
    let mut both = budget(&settings);
    assert_eq!(both.pool_slots(), alone.pool_slots());
    assert_eq!(both.preview_worker_bytes, 768 << 20);
    assert_eq!(both.preview_worker_cpu_percent, 100);
    assert!(both.safety_margin_bytes > alone.safety_margin_bytes);
    assert!(both.fit_preview(needed - 1, || Ok(u64::MAX)).is_none());
    assert!(both.memory_shortage(needed - 1).is_some());
    assert!(
        both.fit_preview(needed, || Ok(u64::MAX))
            .unwrap()
            .contains("memory")
    );
    assert_eq!(both, alone);
}

#[test]
fn the_player_never_displaces_live_or_consumes_the_safety_margin() {
    let unlimited = || Ok(u64::MAX);
    let mut settings = two_cameras(2048);
    settings.recording.recording_capacity = 10_000;
    let live = budget(&settings);
    let total = live.peak_memory_bytes - live.safety_margin_bytes + (2048_u128 << 20);
    let margin = total.div_ceil(20);
    assert!(margin > live.safety_margin_bytes);
    let needed = u64::try_from(total + margin).unwrap();
    let mut both = live.clone();
    assert_eq!(both.fit_web(needed, unlimited), (None, None));
    assert_eq!(both.player_bytes, 2048 << 20);
    assert_eq!(both.safety_margin_bytes, margin);
    let counts = buffers(&settings, 10);
    assert_eq!(Budget::for_session(&settings, &counts, true).unwrap(), both);
    assert_eq!(
        Budget::for_session(&settings, &counts, false).unwrap(),
        live
    );
    assert_eq!(both.peak_memory_bytes, u128::from(needed));
    assert_eq!(both.pool_slots(), live.pool_slots());
    assert_eq!(both.disk_total_bytes, live.disk_total_bytes);
    assert_eq!(both.fit_web(needed, unlimited), (None, None));
    assert_eq!(both.peak_memory_bytes, u128::from(needed));
    for memory in [Ok(needed - 1), Err(io::ErrorKind::PermissionDenied)] {
        let checked_live = std::cell::Cell::new(false);
        let (preview, player) = both.fit_web(u64::MAX, || {
            if checked_live.replace(true) {
                memory.map_err(io::Error::from)
            } else {
                Ok(u64::MAX)
            }
        });
        assert!(preview.is_none());
        assert!(player.unwrap().contains("memory limits"));
        assert_eq!(both, live);
    }
    let (preview, player) = both.fit_web(needed - 1, unlimited);
    assert!(preview.is_none());
    assert!(player.unwrap().contains("memory"));
    assert_eq!(both, live);

    settings.preview.enabled = false;
    let mut alone = budget(&settings);
    assert_eq!(alone.fit_web(u64::MAX, unlimited), (None, None));
    assert_eq!(alone.player_bytes, 0);
    let required = u64::try_from(alone.peak_memory_bytes).unwrap();
    assert_eq!(both.fit_web(required - 1, unlimited), (None, None));
    assert!(both.memory_shortage(required - 1).is_some());
    let (preview, player) = both.fit_web(required, unlimited);
    assert!(preview.unwrap().contains("memory"));
    assert!(player.is_none());
    assert_eq!(both, alone);
}

#[test]
fn unknown_or_insufficient_headroom_costs_only_the_preview() {
    let mut settings = two_cameras(2048);
    let with_preview = budget(&settings);
    let needed = u64::try_from(with_preview.peak_memory_bytes).unwrap();
    settings.preview.enabled = false;
    let alone = budget(&settings);
    let mut exact = with_preview.clone();
    assert!(exact.fit_preview(needed, || Ok(needed)).is_none());
    assert_eq!(exact, with_preview);
    for limit in [
        Ok(needed - 1),
        Err(io::Error::from(io::ErrorKind::PermissionDenied)),
    ] {
        let mut chosen = with_preview.clone();
        let warning = chosen.fit_preview(needed, || limit).unwrap();
        assert!(warning.contains("memory limits"));
        assert_eq!(chosen, alone);
        assert!(
            chosen
                .fit_preview(needed, || panic!("disabled preview"))
                .is_none()
        );
    }
}

/// The numbers were calculated by the Python recorder for equal sessions. It has
/// two working groups instead of four, because only one process handles images.
#[test]
fn estimates_agree_with_the_previous_recorder() {
    let small = session(
        "roi = [0, 0, 640, 480]",
        "pre_trigger_frames = 30\npost_trigger_frames = 30",
        "",
    );
    let full = session(
        "roi = [0, 0, 2448, 2048]",
        "pre_trigger_frames = 120\npost_trigger_frames = 120",
        "",
    );
    let uncompressed = session(
        "roi = [0, 0, 1024, 768]\npixel_format = \"Mono12\"",
        "pre_trigger_frames = 105\npost_trigger_frames = 210\n\
         recording_capacity = 3\nwriter_workers = 2\ngzip_compression_level = 0",
        "roi = [16, 8, 512, 384]\n[camera4]\nhardware_id = \"top\"",
    );
    let agrees = |settings, previous: [u128; 9]| {
        let budget = budget(settings);
        let [
            segment,
            live,
            two_groups,
            buffers,
            writer,
            margin,
            peak,
            artifact,
            disk,
        ] = previous;
        assert_eq!(budget.completed_segment_bytes, segment);
        assert_eq!(budget.live_pre_trigger_bytes, live);
        assert_eq!(budget.capture_working_bytes, 2 * two_groups);
        assert_eq!(budget.acquisition_buffer_bytes, buffers);
        assert_eq!(budget.writer_overhead_bytes, writer);
        assert_eq!(budget.safety_margin_bytes, margin);
        assert_eq!(budget.peak_memory_bytes, peak + two_groups + (512 << 20));
        assert_eq!(budget.disk_artifact_bytes, artifact);
        assert_eq!(budget.disk_total_bytes, disk);
        let capacity = u128::from(settings.recording.recording_capacity);
        assert_eq!(budget.recording_file_bytes * capacity, disk);
    };
    agrees(
        &small,
        [
            36_864_000,
            18_432_000,
            1_228_800,
            6_144_000,
            67_108_864,
            536_870_912,
            1_203_519_488,
            36_864_000,
            39_771_136,
        ],
    );
    agrees(
        &full,
        [
            2_406_481_920,
            1_203_240_960,
            20_054_016,
            100_270_080,
            120_324_096,
            536_870_912,
            4_924_112_896,
            2_406_481_920,
            2_527_916_032,
        ],
    );
    agrees(
        &uncompressed,
        [
            1_114_767_360,
            371_589_120,
            7_077_888,
            35_389_440,
            671_088_640,
            536_870_912,
            5_503_188_992,
            1_156_055_040,
            3_645_081_984,
        ],
    );
}

#[test]
fn the_shared_memory_of_the_camera_process_is_part_of_the_peak() {
    // 33 x 5 and 32 x 5 samples leave most of a page unused.
    let settings = session(
        "roi = [0, 0, 33, 5]",
        "pre_trigger_frames = 3\npost_trigger_frames = 4\nrecording_capacity = 2",
        "roi = [0, 0, 32, 5]",
    );
    let budget = budget(&settings);
    let slots = budget.pool_slots().unwrap();
    assert_eq!(slots.get(), 2 * 7 + 3 + 4);

    let pool = ImagePool::allocate(slot_layout(&settings).unwrap(), slots, 1 << 20).unwrap();
    assert_eq!(budget.shared_memory_bytes, u128::from(pool.bytes()));
    assert_eq!(
        2 * budget.completed_segment_bytes
            + budget.live_pre_trigger_bytes
            + budget.capture_working_bytes,
        budget.shared_memory_bytes
    );
    assert_eq!(
        budget.peak_memory_bytes,
        budget.shared_memory_bytes
            + budget.acquisition_buffer_bytes
            + budget.writer_overhead_bytes
            + budget.process_overhead_bytes
            + (512 << 20)
            + budget.safety_margin_bytes
    );

    // The pool is counted once, whether it is allocated already or not.
    let needed = u64::try_from(budget.peak_memory_bytes).unwrap();
    let machine = Machine {
        memory: Ok(needed - pool.bytes()),
        disk: Ok(u64::MAX),
    };
    let srv = Path::new("/srv");
    let now = Available::measure(&machine, srv).unwrap();
    assert_eq!(budget.shortages(&now).len(), 1);
    let freed = Available::measure_as_if_freed(&machine, srv, &pool).unwrap();
    assert_eq!(budget.shortages(&freed), []);
}

fn two_cameras(width: u32) -> Settings {
    session(
        &format!("roi = [0, 0, {width}, 64]"),
        "pre_trigger_frames = 3\npost_trigger_frames = 5",
        "",
    )
}

fn allocate(settings: &Settings) -> ImagePool {
    let slots = budget(settings).pool_slots().unwrap();
    ImagePool::allocate(slot_layout(settings).unwrap(), slots, 1 << 24).unwrap()
}

/// One group that the recorder keeps, while the camera process is gone.
fn retained_group(pool: &ImagePool) -> ImageLease {
    let (recorder, camera) = UnixStream::pair().unwrap();
    pool.send_to(&recorder).unwrap();
    let camera_side = CameraPool::receive_from(&camera).unwrap();
    camera_side.add_grant(pool.grant().unwrap()).unwrap();
    let filled = camera_side.begin().unwrap().finish();
    pool.accept(filled).unwrap()
}

/// The camera process and the recorder of a session whose recording is still
/// being written, so that its segment and the history fill the pool.
struct BusySession {
    pool: ImagePool,
    camera_side: CameraPool,
    segment: Vec<ImageLease>,
    history: VecDeque<ImageLease>,
    /// Filled slots that the recorder has not accepted yet.
    messages: VecDeque<FilledSlot>,
    next_group: u8,
}

impl BusySession {
    fn start() -> Self {
        let pool = allocate(&two_cameras(64));
        let (recorder, camera) = UnixStream::pair().unwrap();
        pool.send_to(&recorder).unwrap();
        let mut session = Self {
            camera_side: CameraPool::receive_from(&camera).unwrap(),
            pool,
            segment: Vec::new(),
            history: VecDeque::new(),
            messages: VecDeque::new(),
            next_group: 0,
        };
        session.send_grants();
        for _ in 0..8 {
            session.capture().unwrap();
            let message = session.messages.pop_front().unwrap();
            session.segment.push(session.pool.accept(message).unwrap());
        }
        for _ in 0..3 {
            session.capture().unwrap();
            let message = session.messages.pop_front().unwrap();
            let lease = session.pool.accept(message).unwrap();
            session.history.push_back(lease);
        }
        session
    }

    fn send_grants(&self) {
        while let Some(grant) = self.pool.grant() {
            self.camera_side.add_grant(grant).unwrap();
        }
    }

    /// Takes the next group from the SDK, but only if there is a slot for it.
    fn capture(&mut self) -> Result<(), BeginError> {
        let slot = self.camera_side.begin()?;
        for image in slot.images() {
            let samples = vec![self.next_group; image.shape().bytes()];
            image.fill(&samples).unwrap();
        }
        self.messages.push_back(slot.finish());
        self.next_group += 1;
        Ok(())
    }

    /// Adds the oldest message to the history and returns the evicted group.
    fn accept(&mut self) -> ImageLease {
        let message = self.messages.pop_front().unwrap();
        self.history.push_back(self.pool.accept(message).unwrap());
        self.history.pop_front().unwrap()
    }
}

fn group_of(lease: &ImageLease) -> u8 {
    let image = lease.image(CameraName::Camera2).unwrap();
    let mut row = vec![0; image.shape().row_bytes()];
    image.copy_rows(63..64, &mut row);
    assert!(row.iter().all(|sample| *sample == row[0]));
    row[0]
}

#[test]
fn a_late_recorder_delays_a_group_but_loses_none() {
    let mut session = BusySession::start();
    for _ in 0..4 {
        session.capture().unwrap();
    }
    // Group 15 stays in the buffers of the SDK.
    let error = session.capture().unwrap_err();
    assert!(matches!(error, BeginError::NoGrantedSlot));
    assert_eq!(session.next_group, 15);

    let mut evicted = vec![group_of(&session.accept())];
    session.send_grants();
    session.capture().unwrap();
    while !session.messages.is_empty() {
        evicted.push(group_of(&session.accept()));
    }
    evicted.extend(session.history.iter().map(group_of));
    assert_eq!(evicted, Vec::from_iter(8..16));
    let segment: Vec<u8> = session.segment.iter().map(group_of).collect();
    assert_eq!(segment, Vec::from_iter(0..8));
}

#[test]
fn a_preview_and_two_groups_on_their_way_do_not_delay_the_capture() {
    let mut session = BusySession::start();
    session.capture().unwrap();
    session.capture().unwrap();
    // The preview always holds the group that the history dropped last.
    let mut preview = None;
    for group in 13..100 {
        assert_eq!(session.next_group, group);
        session.capture().unwrap();
        drop(preview.replace(session.accept()));
        session.send_grants();
    }
    // Groups 98 and 99 are on their way, and the history holds the three before.
    assert_eq!(preview.as_ref().map(group_of), Some(94));
}

#[test]
fn a_changed_image_size_is_checked_while_images_are_in_use() {
    let (current, smaller) = (two_cameras(1280), two_cameras(1264));
    let pool = allocate(&current);
    let lease = retained_group(&pool);
    // The current session fits exactly.
    let needed = u64::try_from(budget(&current).peak_memory_bytes).unwrap();
    let machine = Machine {
        memory: Ok(needed - pool.bytes()),
        disk: Ok(u64::MAX),
    };

    let available = Available::measure_as_if_freed(&machine, Path::new("/srv"), &pool).unwrap();
    assert_eq!(budget(&current).shortages(&available), []);
    assert_eq!(budget(&smaller).shortages(&available), []);
    drop(lease);
}

#[test]
fn a_pool_with_images_in_use_is_not_replaced() {
    let (current, larger) = (two_cameras(1280), two_cameras(1296));
    let pool = allocate(&current);
    let id = pool.id();
    let lease = retained_group(&pool);
    let layout = slot_layout(&larger).unwrap();
    let slots = budget(&larger).pool_slots().unwrap();
    // The new pool fits only into the memory of the old one.
    let short = Machine {
        memory: Ok(1000),
        disk: Ok(0),
    };

    let error = replace_pool(&short, pool, layout.clone(), slots).unwrap_err();
    assert_eq!(
        error.to_string(),
        "cannot replace retained image storage while old images remain leased; \
         release retained views and retry Apply"
    );
    let ReplaceError::ImagesInUse(pool) = error else {
        panic!("{error:?}");
    };
    assert_eq!((pool.id(), pool.usage().retained), (id, 1));

    drop(lease);
    let enough = Machine {
        memory: Ok(1 << 24),
        disk: Ok(0),
    };
    let pool = replace_pool(&enough, pool, layout.clone(), slots).unwrap();
    assert_eq!(pool.layout(), &layout);
    assert_ne!(pool.id(), id);

    // The memory is measured again after the old pool is gone.
    let error = replace_pool(&short, pool, layout, slots).unwrap_err();
    assert!(matches!(
        error,
        ReplaceError::Allocate(AllocateError::NotEnoughMemory {
            available_bytes: 1000,
            ..
        })
    ));
}

#[test]
fn no_pool_is_allocated_while_the_old_one_keeps_its_memory() {
    let settings = two_cameras(64);
    let pool = allocate(&settings);
    let id = pool.id();
    let layout = slot_layout(&settings).unwrap();
    let slots = budget(&settings).pool_slots().unwrap();
    let machine = Machine {
        memory: Ok(1 << 24),
        disk: Ok(0),
    };
    let error = thread::spawn(move || {
        system_calls::refuse(libc::SYS_munmap);
        replace_pool(&machine, pool, layout, slots).unwrap_err()
    })
    .join()
    .unwrap();
    assert!(error.source().is_some());
    let ReplaceError::NotFreed(FreeError::System { pool, .. }) = error else {
        panic!("{error:?}");
    };
    assert_eq!(pool.id(), id);
}

#[test]
fn a_pool_that_was_not_replaced_can_be_used_again_with_all_slots() {
    let mut session = BusySession::start();
    session.capture().unwrap();
    // The camera process stops and drops its side. Its last message is accepted
    // before the replacement.
    let evicted = session.accept();
    let BusySession {
        pool,
        camera_side,
        segment,
        history,
        ..
    } = session;
    drop(camera_side);
    let larger = two_cameras(1296);
    let layout = slot_layout(&larger).unwrap();
    let slots = budget(&larger).pool_slots().unwrap();
    let machine = Machine {
        memory: Ok(1 << 24),
        disk: Ok(0),
    };
    let error = replace_pool(&machine, pool, layout, slots).unwrap_err();
    let ReplaceError::ImagesInUse(pool) = error else {
        panic!("{error:?}");
    };

    // The slots that the camera process held are not forgotten.
    let (recorder, camera) = UnixStream::pair().unwrap();
    assert!(pool.send_to(&recorder).is_err());
    pool.reclaim_granted();
    pool.send_to(&recorder).unwrap();
    let camera_side = CameraPool::receive_from(&camera).unwrap();
    drop((evicted, segment));
    let retained = history.len() as u32;
    let mut refilled = Vec::new();
    while let Some(grant) = pool.grant() {
        camera_side.add_grant(grant).unwrap();
        let filled = camera_side.begin().unwrap().finish();
        refilled.push(pool.accept(filled).unwrap());
    }
    assert_eq!(refilled.len() as u32, pool.slots() - retained);
    assert_eq!(Vec::from_iter(history.iter().map(group_of)), [9, 10, 11]);
}

#[test]
fn swapped_pages_of_a_pool_are_not_counted_twice() {
    let pool = allocate(&two_cameras(1280));
    let machine = Machine {
        memory: Ok(1000),
        disk: Ok(7),
    };
    let measure = || {
        Available::measure_as_if_freed(&machine, Path::new("/srv"), &pool)
            .unwrap()
            .memory_bytes
    };
    assert_eq!(measure(), 1000 + pool.bytes());

    // Removed pages stand for swapped ones, which no test can enforce.
    let hole = FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE;
    fallocate(memory_of(&pool), hole, 0, 3 * 4096).unwrap();
    assert_eq!(measure(), 1000 + pool.bytes() - 3 * 4096);
}

#[test]
fn a_single_page_that_moves_during_the_measurement_is_not_counted_twice() {
    /// Lets the system move a page after it has said how much memory there is.
    struct Moving<F>(F);

    impl<F: Fn()> System for Moving<F> {
        fn available_memory_bytes(&self) -> io::Result<u64> {
            Ok(1000)
        }

        fn free_disk_bytes(&self, _: &Path) -> io::Result<u64> {
            (self.0)();
            Ok(7)
        }
    }

    let pool = allocate(&two_cameras(64));
    let memory = memory_of(&pool);
    let take_out = || {
        let hole = FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE;
        fallocate(&memory, hole, 4096, 4096).unwrap();
    };
    let bring_back = || assert_eq!(pwrite(&memory, &[1], 4096), Ok(1));
    let expected = 1000 + pool.bytes() - 4096;

    take_out();
    let measured =
        Available::measure_as_if_freed(&Moving(bring_back), Path::new("/srv"), &pool).unwrap();
    assert_eq!(pool.resident_bytes().unwrap(), pool.bytes());
    assert_eq!(measured.memory_bytes, expected);

    let measured =
        Available::measure_as_if_freed(&Moving(take_out), Path::new("/srv"), &pool).unwrap();
    assert_eq!(measured.memory_bytes, expected);
}

/// The memory of a pool, as the camera process gets it.
fn memory_of(pool: &ImagePool) -> OwnedFd {
    let (recorder, camera) = UnixStream::pair().unwrap();
    pool.send_to(&recorder).unwrap();
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut attachments = RecvAncillaryBuffer::new(&mut space);
    let mut message = [0; 256];
    recvmsg(
        &camera,
        &mut [IoSliceMut::new(&mut message)],
        &mut attachments,
        RecvFlags::CMSG_CLOEXEC,
    )
    .unwrap();
    let mut attachments = attachments.drain();
    match attachments.next() {
        Some(RecvAncillaryMessage::ScmRights(mut descriptors)) => descriptors.next().unwrap(),
        _ => panic!("the pool was sent without its memory"),
    }
}

struct Machine {
    memory: Result<u64, io::ErrorKind>,
    disk: Result<u64, io::ErrorKind>,
}

impl System for Machine {
    fn available_memory_bytes(&self) -> io::Result<u64> {
        self.memory.map_err(io::Error::from)
    }

    fn free_disk_bytes(&self, directory: &Path) -> io::Result<u64> {
        assert_eq!(directory, Path::new("/srv"));
        self.disk.map_err(io::Error::from)
    }
}

#[test]
fn the_file_size_limit_applies_to_one_recording_and_the_whole_aligned_pool() {
    let small = budget(&two_cameras(64));
    let recording = u64::try_from(small.recording_file_bytes).unwrap();
    assert_eq!(small.file_size_shortage(recording), None);
    assert_eq!(
        small.file_size_shortage(recording - 1),
        Some(Shortage::FileSize {
            required_bytes: small.recording_file_bytes,
            available_bytes: recording - 1,
        })
    );

    let large = budget(&session(
        "roi = [0, 0, 80, 60]",
        "pre_trigger_frames = 4\npost_trigger_frames = 32\nrecording_capacity = 4",
        "",
    ));
    // Two 4800-byte images occupy three pages in each slot.
    let pool = (4 * 36 + 4 + 4) * 3 * 4096;
    assert!(large.recording_file_bytes < u128::from(pool));
    assert!(large.disk_total_bytes > u128::from(pool));
    assert_eq!(large.file_size_shortage(pool), None);
    let shortage = large.file_size_shortage(pool - 1).unwrap();
    assert_eq!(
        shortage.to_string(),
        format!(
            "shared image pool exceeds the limit for the size of a file \
             ({pool} B required, {} B available)",
            pool - 1
        )
    );
}

#[test]
fn a_session_must_fit_to_the_last_byte() {
    let settings = session(
        "roi = [0, 0, 640, 480]",
        "pre_trigger_frames = 30\npost_trigger_frames = 30",
        "",
    );
    let budget = budget(&settings);
    let takes = Path::new("/srv/takes");
    let require = |memory, disk| {
        let machine = Machine {
            memory: Ok(memory),
            disk: Ok(disk),
        };
        let available = Available::measure(&machine, Path::new("/srv")).unwrap();
        budget.require(&available, takes)
    };
    assert_eq!(require(1_741_619_200, 39_771_136), Ok(()));
    assert_eq!(
        require(1_741_619_199, 39_771_135).unwrap_err().to_string(),
        "Cannot record to /srv/takes: \
         record estimate exceeds available memory \
         (1741619200 B required, 1741619199 B available), \
         record estimate exceeds free disk space \
         (39771136 B required, 39771135 B available)"
    );
    assert_eq!(
        require(u64::MAX, 7),
        Err(CannotRecord::Shortages {
            directory: takes.to_owned(),
            shortages: vec![Shortage::Disk {
                required_bytes: 39_771_136,
                available_bytes: 7
            }]
        })
    );
}

#[test]
fn a_missing_measurement_is_an_error_and_not_a_shortage() {
    let denied = io::ErrorKind::PermissionDenied;
    let measure = |memory, disk| Available::measure(&Machine { memory, disk }, Path::new("/srv"));
    assert!(matches!(
        measure(Err(denied), Ok(1)),
        Err(MeasureError::Memory(_))
    ));
    assert!(matches!(
        measure(Ok(1), Err(denied)),
        Err(MeasureError::Disk { .. })
    ));
}

#[test]
fn a_capacity_near_the_integer_limit_is_refused_with_its_size() {
    let settings = session(
        "roi = [0, 0, 2448, 2048]",
        "pre_trigger_frames = 50000\npost_trigger_frames = 50000\n\
         recording_capacity = 9223372036854775807",
        "",
    );
    let budget = budget(&settings);
    let everything = Available {
        memory_bytes: u64::MAX,
        disk_bytes: u64::MAX,
    };
    // (2^63 - 1) segments of 100000 groups, and one pre-trigger window.
    let group = 2 * 2448 * 2048_u128;
    let shared = group * (((1_u128 << 63) - 1) * 100_000 + 50_004);
    assert_eq!(budget.shared_memory_bytes, shared);
    assert!(budget.peak_memory_bytes > shared);
    assert_eq!(budget.shortages(&everything).len(), 2);
    assert_eq!(
        budget.pool_slots(),
        Err(PoolTooLarge {
            slots: ((1_u128 << 63) - 1) * 100_000 + 50_004,
            bytes: shared
        })
    );
}

#[test]
fn a_session_with_more_slots_than_a_pool_can_have_is_refused() {
    let everything = Available {
        memory_bytes: u64::MAX,
        disk_bytes: u64::MAX,
    };
    let require = |width: u64, height: u64, post_trigger: u32, capacity: u32| {
        let settings = session(
            &format!("roi = [0, 0, {width}, {height}]"),
            &format!(
                "pre_trigger_frames = 0\npost_trigger_frames = {post_trigger}\n\
                 recording_capacity = {capacity}"
            ),
            "",
        );
        let budget = Budget::new(&settings, &buffers(&settings, 1)).unwrap();
        let required = budget.require(&everything, Path::new("/srv/takes"));
        assert_eq!(required.is_ok(), budget.pool_slots().is_ok());
        required
    };
    // 2^32 - 1 slots, then one more.
    assert_eq!(require(1, 1, 1, u32::MAX - 4), Ok(()));
    assert_eq!(
        require(1, 1, 1, u32::MAX - 3).unwrap_err().to_string(),
        "the session keeps 4294967296 groups of images (17592186044416 B) at once, \
         more than one image pool can hold"
    );
    // Five slots of 2^61 bytes fit into 64 bits, but not into an address space.
    let error = require(1 << 30, 1 << 30, 1, 1).unwrap_err();
    assert!(matches!(
        error,
        CannotRecord::PoolTooLarge(PoolTooLarge { slots: 5, .. })
    ));
}

#[test]
fn regions_beyond_every_memory_are_refused() {
    let settings = session(
        "roi = [0, 0, 9223372036854775807, 9223372036854775807]",
        "pre_trigger_frames = 1\npost_trigger_frames = 1",
        "",
    );
    assert_eq!(
        Budget::new(&settings, &buffers(&settings, 10)),
        Err(EstimateTooLarge)
    );
}

#[test]
fn unknown_buffer_counts_are_named_and_prevent_recording() {
    let settings = session(
        "roi = [0, 0, 64, 64]",
        "pre_trigger_frames = 1\npost_trigger_frames = 1",
        "",
    );
    let everything = Available {
        memory_bytes: u64::MAX,
        disk_bytes: u64::MAX,
    };
    for counts in [
        BTreeMap::from([("left".to_owned(), 3)]),
        BTreeMap::from([("left".to_owned(), 3), ("right".to_owned(), 0)]),
    ] {
        let budget = Budget::new(&settings, &counts).unwrap();
        assert_eq!(budget.acquisition_buffer_bytes, 3 * 64 * 64);
        assert_eq!(budget.unknown_buffer_counts, ["right"]);
        assert_eq!(
            budget
                .require(&everything, Path::new("/srv/takes"))
                .unwrap_err()
                .to_string(),
            "acquisition buffer count unavailable for right"
        );
    }
}
