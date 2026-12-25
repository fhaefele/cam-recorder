//! What a session needs, from the text of its file to the refusal.

use std::{collections::BTreeMap, io, os::unix::net::UnixStream, path::Path};

use cam_recorder_budget::{
    Available, Budget, CannotRecord, EstimateTooLarge, MeasureError, Shortage, System, slot_layout,
};
use cam_recorder_config::{DeclaredSession, Settings};
use cam_recorder_images::{CameraPool, ImagePool};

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

/// The numbers were calculated by the Python recorder for equal sessions.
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
    let numbers = |settings| {
        let budget = budget(settings);
        [
            budget.completed_segment_bytes,
            budget.live_pre_trigger_bytes,
            budget.capture_working_bytes,
            budget.acquisition_buffer_bytes,
            budget.writer_overhead_bytes,
            budget.safety_margin_bytes,
            budget.peak_memory_bytes,
            budget.disk_artifact_bytes,
            budget.disk_total_bytes,
        ]
    };
    assert_eq!(
        numbers(&small),
        [
            36_864_000,
            18_432_000,
            1_228_800,
            6_144_000,
            67_108_864,
            536_870_912,
            1_203_519_488,
            36_864_000,
            39_771_136
        ]
    );
    assert_eq!(
        numbers(&full),
        [
            2_406_481_920,
            1_203_240_960,
            20_054_016,
            100_270_080,
            120_324_096,
            536_870_912,
            4_924_112_896,
            2_406_481_920,
            2_527_916_032
        ]
    );
    assert_eq!(
        numbers(&uncompressed),
        [
            1_114_767_360,
            371_589_120,
            7_077_888,
            35_389_440,
            671_088_640,
            536_870_912,
            5_503_188_992,
            1_156_055_040,
            3_645_081_984
        ]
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
    assert_eq!(slots.get(), 2 * 7 + 3 + 2);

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
            + budget.safety_margin_bytes
    );

    // The pool is counted once, whether it is allocated already or not.
    let needed = u64::try_from(budget.peak_memory_bytes).unwrap();
    let measured = Available {
        memory_bytes: needed - pool.bytes(),
        disk_bytes: u64::MAX,
    };
    assert_eq!(budget.shortages(&measured).len(), 1);
    assert_eq!(budget.shortages(&measured.with_kept_pool(&pool)), []);
}

#[test]
fn a_replaced_pool_counts_as_available_only_if_it_can_be_freed() {
    let settings = session(
        "roi = [0, 0, 64, 64]",
        "pre_trigger_frames = 1\npost_trigger_frames = 1",
        "",
    );
    let slots = budget(&settings).pool_slots().unwrap();
    let pool = ImagePool::allocate(slot_layout(&settings).unwrap(), slots, 1 << 20).unwrap();
    let (recorder, camera) = UnixStream::pair().unwrap();
    pool.send_to(&recorder).unwrap();
    let camera_side = CameraPool::receive_from(&camera).unwrap();
    camera_side.add_grant(pool.grant().unwrap()).unwrap();
    let filled = camera_side.begin().unwrap().finish().unwrap();
    let lease = pool.accept(filled).unwrap();
    drop(camera_side);

    let measured = Available {
        memory_bytes: 1000,
        disk_bytes: 7,
    };
    let credited = Available {
        memory_bytes: 1000 + pool.bytes(),
        disk_bytes: 7,
    };
    assert_eq!(measured.with_replaced_pool(&pool), measured);
    assert_eq!(measured.with_kept_pool(&pool), credited);
    let pool = pool.free().unwrap_err();
    drop(lease);
    assert_eq!(measured.with_replaced_pool(&pool), credited);
    assert!(pool.free().is_ok());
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
    assert_eq!(require(1_203_519_488, 39_771_136), Ok(()));
    assert_eq!(
        require(1_203_519_487, 39_771_135).unwrap_err().to_string(),
        "Cannot record to /srv/takes: \
         record estimate exceeds available memory \
         (1203519488 B required, 1203519487 B available), \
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
    let shared = group * (((1_u128 << 63) - 1) * 100_000 + 50_002);
    assert_eq!(budget.shared_memory_bytes, shared);
    assert!(budget.peak_memory_bytes > shared);
    assert_eq!(budget.shortages(&everything).len(), 2);
    assert_eq!(budget.pool_slots(), Err(EstimateTooLarge));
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
