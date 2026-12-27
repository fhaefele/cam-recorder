//! Whatever is in a file, reading it ends soon, without a crash and without
//! asking for much memory.

use cam_recorder_recording::{Impact, OpenError, Playback, Recording, report::Report};
use rust_hdf5::{DatatypeMessage, H5File};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    path::{Path, PathBuf},
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicUsize, Ordering::Relaxed},
        mpsc,
    },
    time::Duration,
};

/// Everything the test process may hold at once. The fixtures have 50 kB, so a
/// file that makes the reader want more has got control over it.
const MEMORY_LIMIT: usize = 256 << 20;
/// Far more than needed on a slow computer.
const TIME_LIMIT: Duration = Duration::from_secs(60);

/// Refuses what exceeds the limit, like a computer without free memory. Code
/// that cannot handle this ends the test process.
struct LimitedMemory;

static IN_USE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static MEMORY: LimitedMemory = LimitedMemory;

// SAFETY: all memory comes from `System` with the layout of the caller, and the
// counters do not touch it. The default `realloc` uses these two functions.
unsafe impl GlobalAlloc for LimitedMemory {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let in_use = IN_USE.fetch_add(layout.size(), Relaxed) + layout.size();
        PEAK.fetch_max(in_use, Relaxed);
        if in_use <= MEMORY_LIMIT {
            // SAFETY: the caller keeps the contract of `alloc`.
            let memory = unsafe { System.alloc(layout) };
            if !memory.is_null() {
                return memory;
            }
        }
        IN_USE.fetch_sub(layout.size(), Relaxed);
        std::ptr::null_mut()
    }

    unsafe fn dealloc(&self, memory: *mut u8, layout: Layout) {
        // SAFETY: `memory` came from `System` with the same layout.
        unsafe { System.dealloc(memory, layout) };
        IN_USE.fetch_sub(layout.size(), Relaxed);
    }
}

/// Keeps other tests of this process from using memory at the same time.
fn alone() -> MutexGuard<'static, ()> {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let guard = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    PEAK.store(IN_USE.load(Relaxed), Relaxed);
    guard
}

fn fixture(name: &str) -> PathBuf {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    data.join(name)
}

/// Does everything that a reader can do with a file.
fn use_everything(path: &Path) {
    let report = Report::new(path);
    let _ = (report.json(&()), report.text());
    let Ok(recording) = Recording::open(path) else {
        return;
    };
    let _ = recording.effective_toml();
    assert_missing_parts_are_errors(&recording);
    for (index, camera) in recording.contents().cameras.iter().enumerate() {
        let images = camera
            .stored_images
            .as_ref()
            .map_or(0, |images| images.count);
        for image in 0..images.min(8) {
            let _ = recording.read_image(index, image);
        }
        if let Playback::Ready(timeline) = recording.playback() {
            for position in 0..timeline.len().min(16) {
                let _ = timeline.image(index, position);
            }
        }
    }
}

/// A part that could not be read must not look like one that was never there.
fn assert_missing_parts_are_errors(recording: &Recording) {
    let contents = recording.contents();
    let is_whole = contents.losses.is_some()
        && contents.evidence.is_some()
        && contents.rejections.by_reason.is_some()
        && contents.rejections.by_source.is_some()
        && contents.cameras.iter().all(|camera| {
            camera.hardware_id.is_some()
                && camera.orientation.is_some()
                && camera.stored_images.is_some()
                && camera.frame_ids.is_some()
                && camera.frame_id_source.is_some()
                && camera.observations.by_status.is_some()
                && camera.observations.with_raw_ticks.is_some()
        });
    assert!(is_whole || recording.findings().errors().next().is_some());
}

/// SplitMix64, so that a seed means the same file on every computer.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }

    fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit as u64) as usize
    }
}

fn damage(valid: &[u8], seed: u64) -> Vec<u8> {
    let mut random = Random(seed);
    let mut bytes = valid.to_vec();
    for _ in 0..=random.below(8) {
        let position = random.below(bytes.len());
        let length = 1 + random.below(4);
        let kind = random.below(4);
        for byte in bytes.iter_mut().skip(position).take(length) {
            match kind {
                0 => *byte = 0xff,
                1 => *byte = 0,
                2 => *byte ^= 1 << random.below(8),
                _ => *byte = random.next() as u8,
            }
        }
    }
    if random.below(16) == 0 {
        bytes.truncate(random.below(valid.len()));
    }
    bytes
}

/// `CAM_RECORDER_DAMAGED_FILES` sets the number of files for a longer run.
#[test]
fn random_damage_neither_crashes_nor_blocks_the_reader() {
    let _alone = alone();
    let count = std::env::var("CAM_RECORDER_DAMAGED_FILES").map_or(500, |count| {
        count
            .parse()
            .expect("CAM_RECORDER_DAMAGED_FILES is a number")
    });
    let valid = ["valid.h5", "valid-latest.h5", "valid-ordered.h5"];
    let valid = valid.map(|name| std::fs::read(fixture(name)).unwrap());
    let directory = tempfile::tempdir().unwrap();
    // This file stays if the reader ends the process.
    let path = directory.path().join("damaged.h5");

    let (files, received) = mpsc::channel::<PathBuf>();
    let (finished, results) = mpsc::channel();
    std::thread::spawn(move || {
        for path in received {
            // A panic also shows with its message in the output of the test.
            let result = std::panic::catch_unwind(|| use_everything(&path));
            if finished.send(result.is_ok()).is_err() {
                return;
            }
        }
    });
    for seed in 0..count {
        std::fs::write(&path, damage(&valid[seed as usize % 3], seed)).unwrap();
        files.send(path.clone()).unwrap();
        match results.recv_timeout(TIME_LIMIT) {
            Ok(true) => {}
            Ok(false) => panic!("the reader panicked with seed {seed}"),
            Err(_) => panic!("the reader hangs with seed {seed}"),
        }
    }
}

#[test]
fn absurd_dimensions_are_refused_without_allocating_them() {
    let _alone = alone();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("huge.h5");
    std::fs::copy(fixture("valid.h5"), &path).unwrap();
    let file = H5File::open_rw(&path).unwrap();
    let root = file.root_group();
    let camera = root.group("Video/Camera_1").unwrap();
    camera.delete_link("images").unwrap();
    camera
        .new_dataset::<u8>()
        .shape([5, 1 << 20, 1 << 20])
        .chunk(&[1, 1 << 10, 1 << 10])
        .create("images")
        .unwrap();
    camera.delete_link("timestamp_ns").unwrap();
    camera
        .new_dataset::<i64>()
        .shape([1 << 40])
        .chunk(&[1 << 10])
        .create("timestamp_ns")
        .unwrap();
    file.close().unwrap();

    let before = IN_USE.load(Relaxed);
    PEAK.store(before, Relaxed);
    let recording = Recording::open(&path).unwrap();
    assert!(recording.read_image(0, 0).is_err());
    assert!(PEAK.load(Relaxed) - before < 8 << 20);

    let problems: Vec<_> = recording
        .findings()
        .iter()
        .filter(|finding| finding.impact == Impact::Images)
        .map(ToString::to_string)
        .collect();
    let expected = [
        "/Video/Camera_1/images: an image is larger than 32 MiB",
        "/Video/Camera_1/timestamp_ns: timestamp_ns: unsupported or excessive metadata vector",
    ];
    assert!(
        expected.iter().all(|e| problems.iter().any(|p| p == e)),
        "{problems:#?}"
    );
    assert!(matches!(recording.playback(), Playback::Refused(_)));
}

/// Opens a file and says how much memory that took.
fn opened(path: &Path) -> (Result<Recording, OpenError>, usize) {
    let before = IN_USE.load(Relaxed);
    PEAK.store(before, Relaxed);
    let recording = Recording::open(path);
    (recording, PEAK.load(Relaxed) - before)
}

/// Copies the valid recording, changes its bytes and makes it as large as they
/// say. The added part takes no space on most disks.
fn enlarged(directory: &Path, change: impl FnOnce(&mut [u8])) -> PathBuf {
    let path = directory.join("sparse.h5");
    let mut bytes = std::fs::read(fixture("valid.h5")).unwrap();
    change(&mut bytes);
    // Where the file says how long it is.
    bytes[40..48].copy_from_slice(&FILE_BYTES.to_le_bytes());
    std::fs::write(&path, bytes).unwrap();
    let file = std::fs::File::options().write(true).open(&path).unwrap();
    file.set_len(FILE_BYTES).unwrap();
    path
}

const FILE_BYTES: u64 = 1 << 30;

#[test]
fn a_size_inside_the_structure_is_checked_before_it_is_read() {
    let _alone = alone();
    let directory = tempfile::tempdir().unwrap();
    // The names of the members of a group.
    let names = enlarged(directory.path(), |bytes| {
        let heap = bytes.windows(4).position(|b| b == b"HEAP").unwrap();
        bytes[heap + 8..][..8].copy_from_slice(&(FILE_BYTES / 2).to_le_bytes());
    });
    let (recording, peak) = opened(&names);
    let problem = recording.err().unwrap().to_string();
    let expected = "metadata value exceeds bounded inspection size";
    assert!(problem.ends_with(expected), "{problem}");
    assert!(peak < 8 << 20, "{peak}");

    // The header of an object.
    let header = enlarged(directory.path(), |bytes| {
        let root = u64::from_le_bytes(bytes[64..72].try_into().unwrap()) as usize;
        bytes[root + 8..][..4].copy_from_slice(&(FILE_BYTES as u32 / 2).to_le_bytes());
    });
    let (recording, peak) = opened(&header);
    let problem = recording.err().unwrap().to_string();
    assert!(problem.ends_with(expected), "{problem}");
    assert!(peak < 8 << 20, "{peak}");
}

#[test]
fn a_stored_chunk_cannot_be_much_larger_than_an_image() {
    let _alone = alone();
    let directory = tempfile::tempdir().unwrap();
    let path = enlarged(directory.path(), |bytes| {
        let index = bytes.windows(5).position(|b| b == b"TREE\x01").unwrap();
        bytes[index + 24..][..4].copy_from_slice(&(FILE_BYTES as u32 / 2).to_le_bytes());
    });
    let (recording, _) = opened(&path);
    let recording = recording.unwrap();
    let problem = "a stored chunk is much larger than its content";
    let mut errors = recording.findings().errors();
    assert!(errors.any(|error| error.problem == problem));
    let before = IN_USE.load(Relaxed);
    PEAK.store(before, Relaxed);
    assert!(recording.read_image(0, 0).is_err() || recording.read_image(1, 0).is_err());
    assert!(PEAK.load(Relaxed) - before < 1 << 20);
}

/// The text of a report is not much longer than what was read, and the parsed
/// values do not need much more memory than the limit for them.
#[test]
fn many_small_values_in_stored_text_are_limited() {
    let _alone = alone();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("values.h5");
    std::fs::copy(fixture("valid.h5"), &path).unwrap();
    let entry = format!("{{\"a\":[{{}}{}]}}", ",{}".repeat(1_000_000));
    let file = H5File::open_rw(&path).unwrap();
    let recording = file.root_group().group("Video/recording").unwrap();
    recording.delete_link("evidence").unwrap();
    let evidence = recording.new_dataset::<u8>().shape([1]);
    let evidence = evidence.datatype(DatatypeMessage::FixedString {
        size: entry.len() as u32,
        padding: 1,
        charset: 1,
    });
    let evidence = evidence.create("evidence").unwrap();
    evidence.write_raw_bytes(entry.as_bytes()).unwrap();
    file.close().unwrap();
    drop(entry);
    let (recording, peak) = opened(&path);
    assert!(recording.unwrap().metadata_use().exhausted);
    assert!(peak < 32 << 20, "{peak}");
}

/// The parser needs about 50 bytes for each line break.
#[test]
fn a_long_session_file_is_not_parsed() {
    let _alone = alone();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("lines.h5");
    std::fs::copy(fixture("valid.h5"), &path).unwrap();
    let text = "\n".repeat(2 << 20);
    let file = H5File::open_rw(&path).unwrap();
    let configuration = file.root_group().group("Video/recording/configuration");
    let configuration = configuration.unwrap();
    let name = "effective-session.toml";
    configuration.delete_link(name).unwrap();
    let file_of_session =
        configuration
            .new_dataset::<u8>()
            .datatype(DatatypeMessage::FixedString {
                size: text.len() as u32,
                padding: 1,
                charset: 1,
            });
    let file_of_session = file_of_session.scalar().create(name).unwrap();
    file_of_session.write_raw_bytes(text.as_bytes()).unwrap();
    file.close().unwrap();
    drop(text);
    let (recording, peak) = opened(&path);
    let recording = recording.unwrap();
    assert!(recording.metadata_use().exhausted);
    assert!(recording.effective_toml().is_err());
    assert!(recording.read_image(0, 0).is_ok());
    assert!(peak < 16 << 20, "{peak}");
}
