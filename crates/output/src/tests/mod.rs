//! Sessions that are disturbed before every single step.

mod crashes;
mod failures;
mod names;
mod swaps;
mod unused;

use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs, io,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{
    CreateError, DataLocation, OutputError, PublishError, Retained, RunDirectory, RunFileError,
    SegmentFile,
    directory::{Gate, Step},
};

const SETTINGS: [&str; 2] = ["revision = 'first'\n", "revision = 'second'\n"];
const FINISHED: &[u8] = b"every frame of the finished segment";
const UNFINISHED: &[u8] = b"some frames of the unfinished segment";
const RUN: &str = "record-20240229T235959.000042Z";

fn start() -> SystemTime {
    UNIX_EPOCH + Duration::new(1_709_251_199, 42_000)
}

/// A place for recordings that do not exist yet, next to a directory that no
/// session may touch.
struct Scene {
    directory: tempfile::TempDir,
}

impl Scene {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let scene = Self { directory };
        fs::create_dir(scene.elsewhere()).unwrap();
        fs::write(scene.precious(), "precious").unwrap();
        scene
    }

    fn root(&self) -> PathBuf {
        fs::canonicalize(self.directory.path()).unwrap()
    }

    fn recordings(&self) -> PathBuf {
        self.root().join("data/recordings")
    }

    fn run(&self) -> PathBuf {
        self.recordings().join(RUN)
    }

    fn elsewhere(&self) -> PathBuf {
        self.root().join("elsewhere")
    }

    fn precious(&self) -> PathBuf {
        self.elsewhere().join("precious")
    }

    fn assert_elsewhere_untouched(&self, context: &str) {
        assert_eq!(
            names(&self.elsewhere()),
            BTreeSet::from(["precious".to_owned()]),
            "{context}"
        );
        assert_eq!(fs::read(self.precious()).unwrap(), b"precious", "{context}");
    }
}

fn names(directory: &Path) -> BTreeSet<String> {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

/// Calls `action` before step number `first` and, if `repeat` is set, before
/// every later one. The counter tells how many steps there were. Steps that only
/// look do not count.
fn gate_at(
    first: usize,
    repeat: bool,
    action: impl Fn(Step, &OsStr) -> io::Result<()> + Send + Sync + 'static,
) -> (Gate, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&count);
    let gate = move |step, name: &OsStr| {
        if step == Step::Examine {
            return Ok(());
        }
        let index = counter.fetch_add(1, Ordering::Relaxed);
        if index == first || (repeat && index > first) {
            action(step, name)
        } else {
            Ok(())
        }
    };
    (Arc::new(gate), count)
}

/// Calls `action` once, before the first step `then` after the step `first`.
fn gate_after(
    first: (Step, &'static str),
    then: Step,
    action: impl Fn() -> io::Result<()> + Send + Sync + 'static,
) -> Gate {
    // 0: before `first`, 1: after it, 2: done
    let phase = AtomicUsize::new(0);
    Arc::new(move |step, name: &OsStr| {
        let current = phase.load(Ordering::Relaxed);
        if current == 0 && (step, name) == (first.0, OsStr::new(first.1)) {
            phase.store(1, Ordering::Relaxed);
        } else if current == 1 && step == then {
            phase.store(2, Ordering::Relaxed);
            return action();
        }
        Ok(())
    })
}

type Steps = Arc<Mutex<Vec<(Step, String)>>>;

/// Writes down every step that does more than look.
fn gate_that_records() -> (Gate, Steps) {
    let steps = Steps::default();
    let seen = Arc::clone(&steps);
    let gate = move |step, name: &OsStr| {
        if step != Step::Examine {
            let name = name.to_str().unwrap().to_owned();
            seen.lock().unwrap().push((step, name));
        }
        Ok(())
    };
    (Arc::new(gate), steps)
}

/// The segment `s` of a new run with all of its data.
fn segment(scene: &Scene, gate: &Gate) -> SegmentFile {
    let mut run = RunDirectory::create_with(&scene.recordings(), start(), gate).unwrap();
    let segment = run.reserve("s").unwrap().create().unwrap();
    segment.file().write_all(FINISHED).unwrap();
    segment
}

/// What a session achieved.
#[derive(Default)]
struct Session {
    created: Option<Result<(), OutputError>>,
    log: Option<Result<(), RunFileError>>,
    settings: Vec<Result<PathBuf, RunFileError>>,
    /// `None` if the name was refused.
    finished: Option<Stored>,
    unfinished: Option<Stored>,
}

type Stored = Result<Result<PathBuf, PublishError>, CreateError>;

/// Goes through everything that a run does with its files. A failure only ends
/// what depends on it.
fn record(recordings: &Path, gate: &Gate, written: impl Fn()) -> Session {
    let mut session = Session::default();
    let mut run = match RunDirectory::create_with(recordings, start(), gate) {
        Ok(run) => run,
        Err(error) => {
            session.created = Some(Err(error));
            return session;
        }
    };
    session.created = Some(Ok(()));
    session.log = Some(
        run.create_log()
            .map(|mut log| log.write_all(b"{}\n").unwrap()),
    );
    for (revision, toml) in (0..).zip(SETTINGS) {
        let saved = run.save_settings(revision, toml);
        session.settings.push(saved.map(|saved| saved.path));
    }
    let create = |run: &mut RunDirectory, stem, content: &[u8]| {
        let created = run.reserve(stem).ok()?.create();
        Some(created.inspect(|segment| segment.file().write_all(content).unwrap()))
    };
    session.finished = create(&mut run, "finished", FINISHED).map(|created| {
        created.map(|segment| {
            written();
            assert_stored(segment.publish(), FINISHED)
        })
    });
    session.unfinished = create(&mut run, "unfinished", UNFINISHED)
        .map(|created| created.map(|segment| assert_stored(segment.keep_incomplete(), UNFINISHED)));
    session
}

/// The path that the error gives for the data.
fn data(error: &PublishError) -> &Path {
    match &error.state.data {
        DataLocation::At(path) => path,
        _ => panic!("no path to the data: {error}"),
    }
}

/// The path of something that could not be removed.
fn path_of(retained: &Retained) -> &Path {
    match retained {
        Retained::At(path) => path,
        Retained::Unknown => panic!("the path is not known"),
    }
}

/// Reads the data from where the recorder says it is right now.
fn assert_stored(
    result: Result<PathBuf, PublishError>,
    content: &[u8],
) -> Result<PathBuf, PublishError> {
    let path = match &result {
        Ok(path) => path,
        Err(error) => data(error),
    };
    assert_eq!(fs::read(path).unwrap(), content);
    result
}

#[test]
fn an_undisturbed_session_leaves_exactly_its_files() {
    let scene = Scene::new();
    let session = record(&scene.recordings(), &crate::directory::open_gate(), || ());
    assert!(session.log.unwrap().is_ok());
    assert_eq!(names(&scene.recordings()), [RUN.to_owned()].into());
    let expected: [(&str, &[u8]); 5] = [
        ("runtime.jsonl", b"{}\n"),
        ("effective-session.toml", SETTINGS[0].as_bytes()),
        ("effective-session-0001.toml", SETTINGS[1].as_bytes()),
        ("finished.h5", FINISHED),
        ("unfinished.incomplete.h5", UNFINISHED),
    ];
    assert_eq!(
        names(&scene.run()),
        expected.map(|(name, _)| name.to_owned()).into()
    );
    for (name, content) in expected {
        assert_eq!(fs::read(scene.run().join(name)).unwrap(), content, "{name}");
    }
    assert_eq!(
        session.finished.unwrap().unwrap().unwrap(),
        scene.run().join("finished.h5")
    );
    assert_eq!(
        session.unfinished.unwrap().unwrap().unwrap(),
        scene.run().join("unfinished.incomplete.h5")
    );
}

/// The order that makes a recording survive a power failure, which a test
/// cannot cause.
#[test]
fn a_recording_is_synced_before_its_name_and_its_name_before_the_removal() {
    let scene = Scene::new();
    let (gate, steps) = gate_that_records();
    record(&scene.recordings(), &gate, || ());
    let steps = steps.lock().unwrap();
    let created = steps
        .iter()
        .position(|step| *step == (Step::CreateFile, "finished.incomplete.h5".to_owned()))
        .unwrap();
    assert_eq!(
        steps[created + 1..created + 8],
        [
            (Step::SyncDirectory, RUN),
            (Step::SyncFile, "finished.incomplete.h5"),
            (Step::SyncDirectory, RUN),
            (Step::Link, "finished.h5"),
            (Step::SyncDirectory, RUN),
            (Step::RemoveFile, "finished.incomplete.h5"),
            (Step::SyncDirectory, RUN),
        ]
        .map(|(step, name)| (step, name.to_owned()))
    );
}
