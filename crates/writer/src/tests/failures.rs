//! Failures, panics and the end of the process while a segment is stored.

use std::{
    collections::BTreeMap,
    env,
    fs::{self, File, Permissions},
    io,
    num::NonZeroUsize,
    os::unix::{
        fs::{FileExt as _, MetadataExt as _, PermissionsExt as _},
        process::ExitStatusExt as _,
    },
    path::{Path, PathBuf},
    process::{self, Command},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering::Relaxed},
    },
    thread,
    time::Duration,
};

use cam_recorder_model::PixelFormat;
use cam_recorder_recording::{CompletionState, Playback, Recording};
use rustix::process::{Resource, Rlimit, Signal, getpid, getrlimit, kill_process, setrlimit};

use super::{
    contents::{ONE, THREE, assert_images, assert_samples},
    rig::{Rig, Setup, names},
};
use crate::{
    Publication,
    probe::{Place, Probe, Production, Step},
    store::write_segment_with,
    write,
};

const PUBLISHED: &str = "take-000001.h5";
const INCOMPLETE: &str = "take-000001.incomplete.h5";
/// Every step before the recording has its final name, in order.
const STEPS: [Step; 10] = [
    Step::Created,
    Step::MetadataWritten,
    Step::ChunkWritten,
    Step::Written,
    Step::Verified,
    Step::Copied,
    Step::RoomMade,
    Step::Overwriting,
    Step::MarkedComplete,
    Step::ReadyToSync,
];

/// Does something when a step is reached for the `count`-th time.
struct At<F> {
    step: Step,
    count: AtomicU32,
    act: F,
}

impl<F: Fn() -> io::Result<()> + Send + Sync> At<F> {
    fn new(step: Step, act: F) -> Self {
        Self {
            step,
            // In the middle of the images.
            count: AtomicU32::new(if step == Step::ChunkWritten { 7 } else { 1 }),
            act,
        }
    }
}

impl<F: Fn() -> io::Result<()> + Send + Sync> Probe for At<F> {
    fn reached(&self, step: Step) -> io::Result<()> {
        if step == self.step && self.count.fetch_sub(1, Relaxed) == 1 {
            (self.act)()?;
        }
        Ok(())
    }
}

fn failure(publication: Publication) -> String {
    match publication {
        Publication::Failed(failure, _) => failure.error,
        other => panic!("stored in spite of the failure: {other:?}"),
    }
}

/// The failed recording has only its temporary name and says that it failed, and the next one is stored as if nothing had happened.
fn assert_only_one_is_lost(mut rig: Rig, step: Step) {
    assert_eq!(rig.retained(), 0);
    assert_eq!(rig.files().into_iter().collect::<Vec<_>>(), [INCOMPLETE]);
    match Recording::open(&rig.path(INCOMPLETE)) {
        Ok(kept) => {
            let state = kept.contents().completion_state();
            let failed = Some(CompletionState::VerificationFailed);
            assert_eq!(state, failed, "{step:?}");
            assert!(matches!(kept.playback(), Playback::Unpublished(_)));
        }
        Err(_) => assert_eq!(step, Step::Created),
    }
    let next = rig.store_with(Arc::new(Production));
    assert!(matches!(next, Publication::Complete(_)), "{next:?}");
}

#[test]
fn a_failure_at_any_step_costs_only_one_recording() {
    for step in STEPS {
        let mut rig = Rig::new(Setup::small());
        let failing = At::new(step, || Err(io::ErrorKind::StorageFull.into()));
        let error = failure(rig.store_with(Arc::new(failing)));
        assert!(error.contains("no storage space"), "{error}");
        assert!(error.contains(INCOMPLETE), "{error}");
        assert_only_one_is_lost(rig, step);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn writeback_failure_at_the_last_flush_prevents_publication() {
    // At level zero, 128 chunks of 128 KiB reach the writeback threshold.
    let setup = Setup {
        cameras: vec![(ONE, 512, 256), (THREE, 512, 256)],
        pre: 2,
        post: 62,
        capacity: 1,
        level: 0,
        ..Setup::small()
    };
    let mut rig = Rig::new(setup).with_images(Box::new(|group, camera, shape, bytes| {
        bytes.clear();
        bytes.resize(shape.bytes(), group as u8 ^ camera as u8);
    }));
    let fail = At::new(Step::Writeback, || {
        Err(io::Error::other("writeback failed"))
    });
    let error = failure(rig.store_with(Arc::new(fail)));
    assert!(error.contains("writeback failed"), "{error}");
    assert_only_one_is_lost(rig, Step::Writeback);
}

#[test]
fn a_panic_at_any_step_costs_only_one_recording() {
    for step in STEPS {
        let mut rig = Rig::new(Setup::small());
        let panicking = At::new(step, || panic!("synthetic panic"));
        let error = failure(rig.store_with(Arc::new(panicking)));
        assert!(error.contains("the writer panicked: synthetic panic"));
        assert_only_one_is_lost(rig, step);
    }
}

/// It must not look like one whose images were all compared.
#[test]
fn a_failed_recording_of_a_capture_that_ended_early_says_so() {
    let mut rig = Rig::new(Setup::small());
    rig.arm();
    let reservation = rig.trigger();
    rig.groups(1);
    rig.stop_capture();
    let handoff = rig.selector.hand_over().unwrap();
    let failing = At::new(
        Step::ChunkWritten,
        || Err(io::ErrorKind::StorageFull.into()),
    );
    failure(rig.store_handoff(reservation, handoff, Arc::new(failing)));
    let kept = Recording::open(&rig.path(INCOMPLETE)).unwrap();
    let state = kept.contents().completion_state();
    assert_eq!(state, Some(CompletionState::VerificationFailed));
    assert_eq!(kept.contents().capture_complete(), Some(false));
}

#[test]
fn a_panic_while_images_are_compressed_costs_only_one_recording() {
    struct Panicking;
    impl Probe for Panicking {
        fn samples(&self, place: Place, _: &mut [u8]) {
            assert!(place.image < 2, "synthetic panic");
        }
    }
    let mut rig = Rig::new(Setup::small());
    let error = failure(rig.store_with(Arc::new(Panicking)));
    assert!(error.contains("synthetic panic"), "{error}");
    assert_only_one_is_lost(rig, Step::ChunkWritten);
}

/// The other threads go on with later chunks, but the writer needs this one
/// first.
#[test]
fn a_panic_while_a_thread_takes_a_chunk_costs_only_one_recording() {
    struct Panicking(AtomicU32);
    impl Probe for Panicking {
        fn source(&self, _: usize, image: u64) -> u64 {
            assert!(self.0.fetch_add(1, Relaxed) != 0, "synthetic panic");
            image
        }
    }
    let test = "a_panic_while_a_thread_takes_a_chunk_costs_only_one_recording";
    if env::var(CHILD).is_err() {
        let directory = tempfile::tempdir().unwrap();
        let output = child(test, "", directory.path());
        assert!(output.status.success(), "{output:?}");
        return;
    }
    // Waiting forever must not keep the other tests from ending.
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(20));
        eprintln!("the writer waits forever");
        process::abort();
    });
    let mut rig = Rig::new(Setup::small());
    rig.threads = NonZeroUsize::new(2).unwrap();
    let error = failure(rig.store_with(Arc::new(Panicking(AtomicU32::new(0)))));
    assert!(error.contains("synthetic panic"), "{error}");
    assert_only_one_is_lost(rig, Step::ChunkWritten);
}

/// Files without a name in the directory of the recording.
fn unnamed_bytes(directory: &Path) -> io::Result<u64> {
    let mut bytes = 0;
    for entry in fs::read_dir("/proc/self/fd")? {
        let path = entry?.path();
        // Other tests open and close files at the same time.
        let (Ok(target), Ok(metadata)) = (fs::read_link(&path), fs::metadata(&path)) else {
            continue;
        };
        if target.starts_with(directory) && metadata.nlink() == 0 {
            bytes += metadata.len();
        }
    }
    Ok(bytes)
}

#[test]
fn room_for_the_end_is_reserved_while_images_are_written() {
    for is_moved in [false, true] {
        let mut rig = Rig::new(Setup::small());
        let (reservation, handoff) = rig.record();
        let mut directory = reservation.path().parent().unwrap().to_owned();
        if is_moved {
            let moved = directory.with_file_name("moved");
            fs::rename(&directory, &moved).unwrap();
            directory = moved;
        }
        let seen = Arc::new(Mutex::new(Vec::new()));
        struct Watch(PathBuf, Arc<Mutex<Vec<(Step, u64)>>>);
        impl Probe for Watch {
            fn reached(&self, step: Step) -> io::Result<()> {
                if matches!(step, Step::ChunkWritten | Step::Written) {
                    let bytes = unnamed_bytes(&self.0)?;
                    self.1.lock().unwrap().push((step, bytes));
                }
                Ok(())
            }
        }
        let watch = Watch(directory, Arc::clone(&seen));
        let publication = rig.store_handoff(reservation, handoff, Arc::new(watch));
        assert!(matches!(publication, Publication::Complete(_)));
        let seen = seen.lock().unwrap();
        let (written, chunks) = seen.split_last().unwrap();
        assert_eq!(*written, (Step::Written, 0));
        assert_eq!(*chunks, [(Step::ChunkWritten, 64 << 10); 20]);
    }
}

#[test]
fn the_error_says_if_no_room_was_reserved() {
    let mut rig = Rig::new(Setup::small());
    let run = rig.path("");
    let allow = |run: &Path, mode| fs::set_permissions(run, Permissions::from_mode(mode));
    struct Unwritable<F>(F);
    impl<F: Fn() -> io::Result<()> + Send + Sync> Probe for Unwritable<F> {
        fn reached(&self, step: Step) -> io::Result<()> {
            match step {
                Step::Created => (self.0)(),
                Step::ChunkWritten => Err(io::ErrorKind::StorageFull.into()),
                _ => Ok(()),
            }
        }
    }
    let unwritable = run.clone();
    let probe = Unwritable(move || allow(&unwritable, 0o500));
    let error = failure(rig.store_with(Arc::new(probe)));
    allow(&run, 0o700).unwrap();
    assert!(error.contains("no storage space"), "{error}");
    assert!(error.contains("No room was reserved"), "{error}");
    assert_only_one_is_lost(rig, Step::ChunkWritten);
}

#[test]
fn an_existing_recording_is_never_touched() {
    const OTHER: &[u8] = b"somebody else's recording";
    for step in [None, Some(Step::ReadyToSync), Some(Step::Cleared)] {
        let mut rig = Rig::new(Setup::small());
        let (reservation, handoff) = rig.record();
        let path = reservation.path();
        let target = path.clone();
        let put = move || fs::write(&target, OTHER);
        let probe: Arc<dyn Probe> = match step {
            None => {
                put().unwrap();
                Arc::new(Production)
            }
            Some(step) => Arc::new(At::new(step, put)),
        };
        let error = failure(rig.store_handoff(reservation, handoff, probe));
        assert!(error.contains(PUBLISHED), "{error}");
        assert_eq!(fs::read(&path).unwrap(), OTHER);
        assert_eq!(rig.retained(), 0);
        if step.is_some() {
            assert!(error.contains(INCOMPLETE), "{error}");
            // It is, but its name keeps everybody from taking it for a finished one.
            let kept = Recording::open(&rig.path(INCOMPLETE)).unwrap();
            let state = kept.contents().completion_state();
            assert_eq!(state, Some(CompletionState::Complete));
            assert!(matches!(kept.playback(), Playback::Unpublished(_)));
        }
    }
}

fn kill() -> io::Result<()> {
    kill_process(getpid(), Signal::KILL)?;
    unreachable!()
}

const CHILD: &str = "CAM_RECORDER_WRITER_TEST_CHILD";

/// Runs one test of this file again in a process of its own, with `argument` in
/// the environment and with files that may not grow without limit.
fn child(test: &str, argument: &str, directory: &Path) -> std::process::Output {
    // An ignored signal stays ignored in the program that the shell becomes.
    // Exceeding the limit is then an error of the call that writes.
    Command::new("sh")
        .args(["-c", r#"trap "" XFSZ; exec "$0" "$@""#])
        .arg(env::current_exe().unwrap())
        .args(["--exact", &format!("tests::failures::{test}")])
        .arg("--nocapture")
        .env(CHILD, argument)
        .env("TMPDIR", directory)
        .output()
        .unwrap()
}

/// What the only run in `directory` contains.
fn run_of(directory: &Path) -> PathBuf {
    let mut path = directory.to_owned();
    for _ in 0..3 {
        let names = names(&path);
        assert_eq!(names.len(), 1, "{names:?}");
        path.extend(names);
    }
    path
}

#[test]
fn a_killed_process_leaves_no_file_that_looks_finished() {
    let steps = || {
        STEPS
            .into_iter()
            .chain([Step::Cleared, Step::Named, Step::Stored])
    };
    if let Ok(argument) = env::var(CHILD) {
        let step = steps().nth(argument.parse().unwrap()).unwrap();
        Rig::new(Setup::small()).store_with(Arc::new(At::new(step, kill)));
        return;
    }
    for (index, step) in steps().enumerate() {
        let directory = tempfile::tempdir().unwrap();
        let test = "a_killed_process_leaves_no_file_that_looks_finished";
        let output = child(test, &index.to_string(), directory.path());
        assert_eq!(output.status.signal(), Some(9), "{output:?}");
        let run = run_of(directory.path());
        let names: Vec<_> = names(&run).into_iter().collect();
        if matches!(step, Step::Named | Step::Stored) {
            if step == Step::Named {
                assert_eq!(names, [PUBLISHED, INCOMPLETE]);
            } else {
                assert_eq!(names, [PUBLISHED]);
            }
            let recording = Recording::open(&run.join(PUBLISHED)).unwrap();
            assert_eq!(recording.findings().iter().next(), None);
            assert!(matches!(recording.playback(), Playback::Ready(_)));
        } else {
            assert_eq!(names, [INCOMPLETE]);
            if let Ok(recording) = Recording::open(&run.join(INCOMPLETE)) {
                let playback = recording.playback();
                assert!(matches!(playback, Playback::Unpublished(_)), "{step:?}");
            }
            if step >= Step::Written {
                assert_all_images(&run.join(INCOMPLETE));
            }
        }
    }
}

/// The images that can be read, by camera. Each must be the right one.
fn recovered(recording: &Recording) -> Vec<usize> {
    let cameras = recording.contents().cameras.iter().zip([ONE, THREE]);
    let read = cameras.enumerate().map(|(index, (camera, name))| {
        let count = camera.stored_images.as_ref().unwrap().count;
        let is_readable = |&image: &u64| match recording.read_image(index, image) {
            Ok(samples) => {
                assert_samples(&samples, image, name, (24, 260), PixelFormat::Mono8);
                true
            }
            Err(_) => false,
        };
        (0..count).filter(is_readable).count()
    });
    read.collect()
}

#[track_caller]
fn assert_all_images(path: &Path) {
    assert_eq!(recovered(&Recording::open(path).unwrap()), [5, 5]);
}

/// The outcome changes twice after the recording was compared, and the process
/// ends while the file is adapted to that. The list of losses is long.
#[test]
fn a_killed_process_costs_no_image_of_a_recording_that_was_compared() {
    const LOST: u32 = 1000;
    let test = "a_killed_process_costs_no_image_of_a_recording_that_was_compared";
    // Three marks with one write each, and two changes with two.
    let writes = (1..=7).map(|count| (Step::Overwriting, count));
    let changes = (1..=5).map(|count| (Step::RoomMade, count));
    let others = [(Step::Verified, 2), (Step::MarkedComplete, 2)];
    let mut kills = writes.chain(changes).chain(others);
    if let Ok(argument) = env::var(CHILD) {
        let (step, count) = kills.nth(argument.parse().unwrap()).unwrap();
        let killed = At {
            step,
            count: AtomicU32::new(count),
            act: kill,
        };
        let mut rig = Rig::new(Setup::long(LOST));
        let (reservation, handoff) = rig.record_losses();
        let (segment, outcome) = (handoff.segment, handoff.provisional_outcome);
        let session = Arc::clone(&rig.session);
        let killed = Arc::new(killed);
        let written =
            write_segment_with(reservation, segment, outcome, session, rig.threads, killed);
        let (slot, written) = rig.rewrite(handoff.slot, written.unwrap(), "first");
        let _never = rig.rewrite(slot, written, "second");
        return;
    }
    for (index, kill) in kills.enumerate() {
        let directory = tempfile::tempdir().unwrap();
        let output = child(test, &index.to_string(), directory.path());
        assert_eq!(output.status.signal(), Some(9), "{kill:?}: {output:?}");
        let recording = Recording::open(&run_of(directory.path()).join(INCOMPLETE)).unwrap();
        let groups: Vec<_> = (0..2 + u64::from(LOST)).collect();
        assert_images(&recording, ONE, &groups[..2], PixelFormat::Mono8);
        assert_images(&recording, THREE, &groups, PixelFormat::Mono8);
        let contents = recording.contents();
        assert_eq!(contents.valid(), Some(false), "{kill:?}");
        let losses = contents.losses.as_ref().unwrap().len();
        assert!(losses >= LOST as usize, "{kill:?}: {losses}");
    }
}

/// A name in a directory in memory would stay behind when the process is killed.
#[test]
fn the_copy_for_a_change_has_no_name() {
    let test = "the_copy_for_a_change_has_no_name";
    if env::var(CHILD).is_err() {
        let directory = tempfile::tempdir().unwrap();
        let output = child(test, "", directory.path());
        assert!(output.status.success(), "{output:?}");
        return;
    }
    // Nothing else runs in this process, but it can have files of the one that
    // started it, because the library lets them pass.
    let open_files = || -> io::Result<BTreeMap<PathBuf, PathBuf>> {
        let entries = fs::read_dir("/proc/self/fd")?;
        let paths = entries.map(|entry| Ok(entry?.path()));
        let paths = paths.collect::<io::Result<Vec<_>>>()?;
        // The directory that was read here is closed again.
        let opened = paths.into_iter();
        let opened = opened.filter_map(|path| Some((path.clone(), fs::read_link(&path).ok()?)));
        Ok(opened.collect())
    };
    let inherited = open_files().unwrap();
    let mut rig = Rig::new(Setup::small());
    let recording = rig.path(INCOMPLETE);
    let looked = At::new(Step::Copied, move || {
        let mut copies = 0;
        for (path, target) in open_files()? {
            if inherited.contains_key(&path) || target == recording {
                continue;
            }
            let metadata = fs::metadata(&path)?;
            assert!(!metadata.is_file() || metadata.nlink() == 0, "{target:?}");
            copies += u32::from(target == Path::new("/memfd:recording (deleted)"));
        }
        assert_eq!(copies, 1);
        Ok(())
    });
    let publication = rig.store_with(Arc::new(looked));
    let is_complete = matches!(publication, Publication::Complete(_));
    assert!(is_complete, "{publication:?}");
}

/// A file that is marked as failed can be damaged anywhere. The memory for that
/// must not depend on what it says or on its size.
#[test]
fn marking_a_large_damaged_file_needs_little_memory() {
    const LENGTH: u64 = 2 << 30;
    const HEAD: u64 = 65_536;
    let test = "marking_a_large_damaged_file_needs_little_memory";
    if env::var(CHILD).is_err() {
        let directory = tempfile::tempdir().unwrap();
        let output = child(test, "", directory.path());
        assert!(output.status.success(), "{output:?}");
        return;
    }
    let largest = getrlimit(Resource::As);
    let limit = Rlimit {
        current: Some(512 << 20),
        ..largest
    };
    setrlimit(Resource::As, limit).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("damaged.h5");
    let file = File::create_new(&path).unwrap();
    file.set_len(LENGTH).unwrap();
    for (images, end) in [
        (HEAD..LENGTH, 0),
        (HEAD..LENGTH, HEAD),
        (HEAD..LENGTH, LENGTH - 1),
        (HEAD..LENGTH, LENGTH + 1),
        (HEAD..LENGTH, u64::MAX),
        // The place of the images is known only in part, or not at all.
        (HEAD..u64::MAX, HEAD - 1),
        (HEAD..u64::MAX, LENGTH + 1),
        (0..0, LENGTH),
        // These are possible, but there is nothing to change.
        (0..0, 0),
        (0..0, HEAD),
        (HEAD..LENGTH, LENGTH),
        (HEAD..u64::MAX, HEAD),
        (HEAD..u64::MAX, LENGTH),
    ] {
        let mut head = *b"\x89HDF\r\n\x1a\n\0\0\0\0\0\x08\x08\0\x04\0\x10\0\0\0\0\0\
            \0\0\0\0\0\0\0\0\xff\xff\xff\xff\xff\xff\xff\xff\0\0\0\0\0\0\0\0";
        head[40..].copy_from_slice(&end.to_le_bytes());
        file.write_all_at(&head, 0).unwrap();
        let marked = write::mark(
            &path,
            &images,
            write::CompletionState::VerificationFailed,
            &Production,
        );
        assert!(marked.is_err(), "{images:?}, {end}");
        assert_eq!(file.metadata().unwrap().len(), LENGTH);
        let mut after = [0; 48];
        file.read_exact_at(&mut after, 0).unwrap();
        assert_eq!(after, head);
    }
}

fn store_with_late_fault(
    rig: &mut Rig,
    probe: Arc<dyn Probe>,
    before_the_change: impl FnOnce(),
) -> Publication {
    let (reservation, handoff) = rig.record();
    let (segment, outcome) = (handoff.segment, handoff.provisional_outcome);
    let session = Arc::clone(&rig.session);
    let written = write_segment_with(reservation, segment, outcome, session, rig.threads, probe);
    rig.fault("the board lost its clock", 0);
    before_the_change();
    rig.publish(handoff.slot, written)
}

/// No byte or only a few are left when a recording that was compared has to say
/// something else.
#[test]
fn a_full_disk_costs_no_image_of_a_recording_that_was_compared() {
    let test = "a_full_disk_costs_no_image_of_a_recording_that_was_compared";
    if env::var(CHILD).is_err() {
        let directory = tempfile::tempdir().unwrap();
        let output = child(test, "", directory.path());
        assert!(output.status.success(), "{output:?}");
        return;
    }
    let largest = getrlimit(Resource::Fsize);
    let maximum = largest.maximum;
    let fill = move |path: &Path, room: u64| {
        let limit = Rlimit {
            current: Some(fs::metadata(path).unwrap().len() + room),
            maximum,
        };
        setrlimit(Resource::Fsize, limit).unwrap();
    };
    let (mut stored, mut unmarked) = (0, 0);
    for room in [0, 1, 50, 114, 200, 1000, 5000, 20_000] {
        for failing in [None, Some(Step::Verified), Some(Step::ReadyToSync)] {
            let mut rig = Rig::new(Setup::small());
            let path = rig.path(INCOMPLETE);
            let publication = match failing {
                None => {
                    let fill = || fill(&path, room);
                    store_with_late_fault(&mut rig, Arc::new(Production), fill)
                }
                Some(step) => {
                    let path = path.clone();
                    rig.store_with(Arc::new(At::new(step, move || {
                        fill(&path, room);
                        Err(io::ErrorKind::StorageFull.into())
                    })))
                }
            };
            setrlimit(Resource::Fsize, largest).unwrap();
            if let (Publication::Complete(_), None) = (&publication, failing) {
                stored += 1;
                continue;
            }
            let error = failure(publication);
            let context = format!("{room}, {failing:?}: {error}");
            assert!(error.contains(INCOMPLETE), "{context}");
            assert_all_images(&path);
            let kept = Recording::open(&path).unwrap();
            let is_unmarked = error.contains("could not be marked as failed");
            let expected = if is_unmarked {
                CompletionState::Incomplete
            } else {
                CompletionState::VerificationFailed
            };
            let state = kept.contents().completion_state();
            assert_eq!(state, Some(expected), "{context}");
            unmarked += u32::from(is_unmarked);
        }
    }
    // Without room everything stays as it is, and little is enough.
    assert!(stored > 0 && unmarked > 0, "{stored}, {unmarked}");
}

/// The structure of the file is on the disk before all images are.
#[test]
fn a_killed_process_leaves_the_images_so_far() {
    let test = "a_killed_process_leaves_the_images_so_far";
    let mut setup = Setup::small();
    setup.post = 40;
    if env::var(CHILD).is_ok() {
        let killed = At {
            step: Step::ChunkWritten,
            count: AtomicU32::new(150),
            act: kill,
        };
        Rig::new(setup).store_with(Arc::new(killed));
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let output = child(test, "", directory.path());
    assert_eq!(output.status.signal(), Some(9), "{output:?}");
    let path = run_of(directory.path()).join(INCOMPLETE);
    let recording = Recording::open(&path).unwrap();
    let state = recording.contents().completion_state();
    assert_eq!(state, Some(CompletionState::Incomplete));
    // Of 150 chunks, 128 were there when the structure was written last. An
    // image has two.
    assert_eq!(recovered(&recording), [42, 22]);
}

#[test]
fn a_full_disk_costs_only_the_recordings_that_do_not_fit() {
    let test = "a_full_disk_costs_only_the_recordings_that_do_not_fit";
    if env::var(CHILD).is_err() {
        let directory = tempfile::tempdir().unwrap();
        let output = child(test, "", directory.path());
        assert!(output.status.success(), "{output:?}");
        return;
    }
    let mut setup = Setup::small();
    setup.pre = 1;
    setup.post = 1;
    let mut rig = Rig::new(setup);
    let largest = getrlimit(Resource::Fsize);
    let limit = |bytes| {
        let limit = Rlimit {
            current: Some(bytes),
            ..largest
        };
        setrlimit(Resource::Fsize, limit).unwrap();
    };
    let Publication::Complete(event) = rig.store_with(Arc::new(Production)) else {
        panic!("not stored without a limit");
    };
    let needed = fs::metadata(&event.path).unwrap().len();
    let mut failed = 0;
    // Other images need a little more or less.
    for bytes in (0..needed - 1000).step_by(3000) {
        let (reservation, handoff) = rig.record();
        let path = reservation.path();
        limit(bytes);
        let publication = rig.store_handoff(reservation, handoff, Arc::new(Production));
        setrlimit(Resource::Fsize, largest).unwrap();
        let error = failure(publication);
        assert!(error.contains("File too large"), "{bytes}: {error}");
        assert!(!path.exists(), "{bytes}");
        failed += 1;
        let kept = path.with_extension("incomplete.h5");
        if let Ok(kept) = Recording::open(&kept) {
            let state = kept.contents().completion_state();
            let expected = if error.contains("could not be marked as failed") {
                CompletionState::Incomplete
            } else {
                CompletionState::VerificationFailed
            };
            assert_eq!(state, Some(expected), "{bytes}: {error}");
            recovered(&kept);
        }
    }
    assert!(failed > 10);
    assert_eq!(rig.files().len(), 1 + failed);
    let next = rig.store_with(Arc::new(Production));
    assert!(matches!(next, Publication::Complete(_)), "{next:?}");
    assert_eq!(rig.retained(), 0);
}

/// Replay the writes of the fifth flush, as traced with pwrite64. By then the
/// first camera is complete and the second has 64 images of two chunks each.
#[test]
fn interrupted_index_update() {
    struct Snapshots {
        path: PathBuf,
        chunks: AtomicU32,
        files: Mutex<Vec<Vec<u8>>>,
    }
    impl Probe for Snapshots {
        fn reached(&self, step: Step) -> io::Result<()> {
            if step == Step::ChunkWritten && matches!(self.chunks.fetch_add(1, Relaxed), 511 | 639)
            {
                self.files.lock().unwrap().push(fs::read(&self.path)?);
            }
            Ok(())
        }
    }

    let mut setup = Setup::small();
    setup.post = 190;
    let mut rig = Rig::new(setup);
    let snapshots = Arc::new(Snapshots {
        path: rig.path(INCOMPLETE),
        chunks: AtomicU32::new(0),
        files: Mutex::default(),
    });
    rig.store_with(snapshots.clone());
    let files = snapshots.files.lock().unwrap();
    let [before, after] = files.as_slice() else {
        panic!("missing flush")
    };
    // Two new leaves, one extended leaf and its parent. All other changes
    // except the superblock are image data written before the index.
    let nodes = after
        .windows(5)
        .enumerate()
        .filter(|(_, bytes)| *bytes == b"TREE\x01");
    let mut cut = after.clone();
    cut[..before.len()].copy_from_slice(before);
    let mut writes = Vec::new();
    for (at, _) in nodes {
        let block = at..at + 3136;
        if before.get(block.clone()) != Some(&after[block.clone()]) {
            if at >= before.len() {
                cut[block.clone()].fill(0);
            }
            writes.push(block);
        }
    }
    assert_eq!(writes.len(), 4);
    writes.push(0..96);
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join(INCOMPLETE);
    for write in writes {
        fs::write(&path, &cut).unwrap();
        let recording = Recording::open(&path).unwrap();
        assert!(!recording.is_published());
        // The HDF5 library sees the new chunks only after the new end.
        assert_eq!(recovered(&recording), [192, 64], "before {write:?}");
        cut[write.clone()].copy_from_slice(&after[write]);
    }
    assert!(&cut == after);
    fs::write(&path, &cut).unwrap();
    assert_eq!(recovered(&Recording::open(&path).unwrap()), [192, 128]);
}
