use std::{collections::BTreeSet, fs, io, os::unix::fs::MetadataExt as _, sync::atomic::Ordering};

use rustix::io::Errno;

use super::*;
use crate::{
    Durability, NameState, PublishStep, ReserveError, check_output,
    directory::{Directory, open_gate},
    probe::check_with,
};

fn no_space() -> io::Error {
    Errno::NOSPC.into()
}

fn retained_paths(error: &RunFileError) -> Vec<PathBuf> {
    let paths = error.retained.iter().map(path_of);
    paths.map(Path::to_owned).collect()
}

/// Checks what a failed or successful publication says against the disk, and
/// adds the files it accounts for.
fn check_publication(result: &Stored, stem: &str, run: &Path, accounted: &mut BTreeSet<String>) {
    let (published, incomplete) = (format!("{stem}.h5"), format!("{stem}.incomplete.h5"));
    match result {
        Err(error) => {
            let retained = error.retained.iter();
            accounted.extend(retained.map(path_of).map(|path| {
                assert!(error.to_string().contains(path.to_str().unwrap()));
                path.file_name().unwrap().to_str().unwrap().to_owned()
            }));
        }
        Ok(Ok(path)) => {
            accounted.insert(path.file_name().unwrap().to_str().unwrap().to_owned());
        }
        Ok(Err(error)) => {
            for (name, state) in [
                (published, error.state.final_name),
                (incomplete, error.state.temporary_name),
            ] {
                let expected = if run.join(&name).exists() {
                    accounted.insert(name);
                    NameState::ThisFile
                } else {
                    NameState::Missing
                };
                assert_eq!(state, expected, "{error}");
            }
            let data = data(error);
            assert!(
                error
                    .to_string()
                    .contains(data.parent().unwrap().to_str().unwrap())
            );
        }
    }
}

/// Fails step after step, once and from then on, and compares every report
/// with the files that exist.
#[test]
fn every_failure_reports_the_files_that_exist() {
    for repeat in [false, true] {
        for index in 0.. {
            let scene = Scene::new();
            let (gate, count) = gate_at(index, repeat, |_, _| Err(no_space()));
            let session = record(&scene.recordings(), &gate, || ());
            if count.load(Ordering::Relaxed) <= index {
                assert!(index > 30, "the session has more steps than that");
                break;
            }
            let probes = |directory: PathBuf| {
                let found = directory.exists().then(|| names(&directory));
                found
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|name| name.starts_with(".cam-recorder-check-"))
                    .map(|name| directory.join(name))
                    .collect::<Vec<_>>()
            };
            let left = [
                probes(scene.root()),
                probes(scene.root().join("data")),
                probes(scene.recordings()),
            ]
            .concat();
            if let Err(error) = session.created.unwrap() {
                let named: Vec<PathBuf> = match &error {
                    OutputError::Probe(error) => error
                        .retained()
                        .map(|retained| path_of(retained).to_owned())
                        .collect(),
                    OutputError::Run { retained, .. } => retained
                        .iter()
                        .map(|retained| path_of(retained).to_owned())
                        .collect(),
                    OutputError::Access { .. } => Vec::new(),
                };
                let run = scene.run().exists().then(|| scene.run());
                assert_eq!(named, [left, run.into_iter().collect()].concat(), "{error}");
                for path in named {
                    assert!(error.to_string().contains(path.to_str().unwrap()));
                }
                continue;
            }
            assert!(left.is_empty());
            let mut accounted = BTreeSet::new();
            let mut account = |paths: &[PathBuf]| {
                accounted.extend(
                    paths
                        .iter()
                        .map(|path| path.file_name().unwrap().to_str().unwrap().to_owned()),
                );
            };
            match &session.log.unwrap() {
                Ok(()) => account(&[scene.run().join("runtime.jsonl")]),
                Err(error) => account(&retained_paths(error)),
            }
            for (saved, content) in session.settings.iter().zip(SETTINGS) {
                match saved {
                    Ok(path) => {
                        account(std::slice::from_ref(path));
                        assert_eq!(fs::read_to_string(path).unwrap(), content);
                    }
                    Err(error) => account(&retained_paths(error)),
                }
            }
            if let Some(result) = &session.finished {
                check_publication(result, "finished", &scene.run(), &mut accounted);
            }
            if let Some(result) = &session.unfinished {
                check_publication(result, "unfinished", &scene.run(), &mut accounted);
            }
            assert_eq!(
                names(&scene.run()),
                accounted,
                "step {index}, repeat {repeat}"
            );
        }
    }
}

/// A segment with content whose publication `error` stops at `step`.
fn stop_publication(scene: &Scene, stop: Step, error: fn() -> io::Error) -> PublishError {
    let gate: Gate = Arc::new(move |step, name| {
        let is_segment = name == "s.h5" || name == "s.incomplete.h5";
        if step == stop && is_segment {
            Err(error())
        } else {
            Ok(())
        }
    });
    segment(scene, &gate).publish().unwrap_err()
}

/// The system reports lost writes once, so a second attempt would succeed.
#[test]
fn a_recording_that_failed_to_sync_is_never_published() {
    let scene = Scene::new();
    let failed_once = AtomicUsize::new(0);
    let gate: Gate = Arc::new(move |step, name| {
        if step == Step::SyncFile
            && name == "s.incomplete.h5"
            && failed_once.fetch_add(1, Ordering::Relaxed) == 0
        {
            return Err(no_space());
        }
        Ok(())
    });
    let error = segment(&scene, &gate).publish().unwrap_err();
    assert_eq!(error.step, PublishStep::SyncFile);
    assert_eq!(error.state.durability, Durability::Damaged);
    assert!(error.to_string().contains("Parts of it may be missing"));
    let error = error.into_unpublished().unwrap().publish().unwrap_err();
    assert_eq!(error.step, PublishStep::SyncFile);
    let error = error
        .into_unpublished()
        .unwrap()
        .keep_incomplete()
        .unwrap_err();
    assert_eq!(error.step, PublishStep::SyncFile);
    assert_eq!(names(&scene.run()), ["s.incomplete.h5".to_owned()].into());
}

#[test]
fn a_recording_that_was_not_to_be_linked_yet_can_be_marked_and_stored() {
    let scene = Scene::new();
    let written = (Step::SyncFile, "s.incomplete.h5");
    let gate = gate_after(written, Step::SyncDirectory, || Err(no_space()));
    let error = segment(&scene, &gate).publish().unwrap_err();
    let incomplete = scene.run().join("s.incomplete.h5");
    assert_eq!(error.step, PublishStep::SyncTemporaryName);
    assert_eq!(data(&error), incomplete);
    let segment = error.into_unpublished().unwrap();
    segment.file().write_all(b", failed").unwrap();
    assert_eq!(segment.keep_incomplete().unwrap(), incomplete);
    assert_eq!(
        fs::read(&incomplete).unwrap(),
        [FINISHED, b", failed"].concat()
    );
}

/// The recorder decides at the last moment whether the recording may have its
/// final name, and must not wait for the disk while it does.
#[test]
fn nothing_but_the_link_happens_between_sync_and_finish() {
    let scene = Scene::new();
    let (gate, steps) = gate_that_records();
    let synced = segment(&scene, &gate).sync().unwrap();
    // What changes in the meantime is synced again.
    let segment = synced.into_file();
    segment.file().write_all(b", changed").unwrap();
    let synced = segment.sync().unwrap();
    let before = steps.lock().unwrap().len();
    let named = synced.give_final_name();
    let link = (Step::Link, "s.h5".to_owned());
    assert_eq!(steps.lock().unwrap()[before..], [link]);
    let original = fs::metadata(scene.run().join("s.incomplete.h5")).unwrap();
    assert_eq!(original.nlink(), 2);
    let (path, metadata) = named.finish_with_metadata().unwrap();
    let metadata = metadata.unwrap();
    assert_eq!(
        (metadata.dev(), metadata.ino()),
        (original.dev(), original.ino())
    );
    assert_eq!(metadata.nlink(), 1);
    assert_eq!(path, scene.run().join("s.h5"));
    assert_eq!(fs::read(path).unwrap(), [FINISHED, b", changed"].concat());
    let steps = steps.lock().unwrap();
    let synced = steps[..before].iter().rev();
    let last: Vec<_> = synced.take(2).map(|(step, _)| *step).collect();
    assert_eq!(last, [Step::SyncDirectory, Step::SyncFile]);
}

#[test]
fn a_published_recording_with_two_names_is_not_given_back() {
    let scene = Scene::new();
    let error = stop_publication(&scene, Step::RemoveFile, || Errno::ACCESS.into());
    let (published, incomplete) = (
        scene.run().join("s.h5"),
        scene.run().join("s.incomplete.h5"),
    );
    assert_eq!(
        error.to_string(),
        format!(
            "recording published to {}, but could not remove incomplete link {}: {}",
            published.display(),
            incomplete.display(),
            io::Error::from(Errno::ACCESS)
        )
    );
    assert_eq!(
        fs::metadata(published).unwrap().ino(),
        fs::metadata(incomplete).unwrap().ino()
    );
    assert!(error.into_unpublished().is_none());
}

/// The server of a network file system can create the link and lose the answer.
#[test]
fn a_link_that_exists_despite_an_error_counts() {
    let scene = Scene::new();
    let run = scene.run();
    let gate: Gate = Arc::new(move |step, name| {
        if step == Step::Link && name == "s.h5" {
            fs::hard_link(run.join("s.incomplete.h5"), run.join("s.h5"))?;
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    });
    segment(&scene, &gate).publish().unwrap();
    assert_eq!(names(&scene.run()), ["s.h5".to_owned()].into());
}

/// Some file systems, for example encrypted ones, allow fewer than 255 bytes.
#[test]
fn a_name_that_is_too_long_for_the_file_system_is_refused() {
    const LIMIT: usize = 143;
    let scene = Scene::new();
    let gate: Gate = Arc::new(|step, name| match step {
        Step::TryName | Step::CreateFile if name.len() > LIMIT => Err(Errno::NAMETOOLONG.into()),
        _ => Ok(()),
    });
    let mut run = RunDirectory::create_with(&scene.recordings(), start(), &gate).unwrap();
    let longest = LIMIT - ".incomplete.h5".len();
    run.reserve(&"n".repeat(longest)).unwrap().create().unwrap();
    // The final name of this one would still fit.
    let error = run.reserve(&"m".repeat(longest + 1)).err().unwrap();
    assert!(matches!(error, ReserveError::Unavailable { .. }), "{error}");
    // Here the number makes the name too long.
    assert!(run.reserve(&"n".repeat(longest)).is_err());

    // The system is really asked.
    let nearest = Directory::open_nearest(&scene.root(), &open_gate()).unwrap();
    let error = nearest.directory.is_taken(&"n".repeat(256)).unwrap_err();
    assert_eq!(Errno::from_io_error(&error), Some(Errno::NAMETOOLONG));
}

#[test]
fn a_file_system_without_hard_links_is_refused_before_anything_is_created() {
    let scene = Scene::new();
    for errno in [Errno::PERM, Errno::OPNOTSUPP] {
        let gate: Gate = Arc::new(move |step, _| match step {
            Step::Link => Err(errno.into()),
            _ => Ok(()),
        });
        let recordings = scene.recordings();
        let errors = [
            check_with(&recordings, &gate).err().unwrap(),
            RunDirectory::create_with(&recordings, start(), &gate)
                .err()
                .unwrap(),
        ];
        for error in errors {
            let text = error.to_string();
            assert!(
                text.starts_with(&format!(
                    "Cannot write and hard-link a recording in {}: the file system does not \
                     support hard links",
                    scene.root().display()
                )),
                "{text}"
            );
        }
        assert_eq!(names(&scene.root()), ["elsewhere".to_owned()].into());
    }
}

/// The start repeats the whole check before it creates anything that stays.
#[test]
fn whatever_stops_the_check_stops_the_start() {
    // Each probe has a different name.
    let without_number = |text: &str| {
        let mut parts = text.split(".cam-recorder-check-");
        let first = parts.next().unwrap().to_owned();
        parts.fold(first, |text, part| text + "PROBE" + &part[16..])
    };
    for recordings in ["above/recordings", "above/new/recordings"] {
        let scene = Scene::new();
        fs::create_dir_all(scene.root().join("above/recordings")).unwrap();
        let recordings = scene.root().join(recordings);
        let start_with = |gate: &Gate| RunDirectory::create_with(&recordings, start(), gate);

        let steps_of = |run: &dyn Fn(&Gate)| {
            let (gate, steps) = gate_that_records();
            run(&gate);
            let steps = steps.lock().unwrap();
            let steps = steps.iter();
            Vec::from_iter(steps.map(|(step, name)| (*step, without_number(name))))
        };
        let checked = steps_of(&|gate| drop(check_with(&recordings, gate).unwrap()));
        assert!(checked.contains(&(Step::SyncDirectory, "above".to_owned())));

        for (index, step) in checked.iter().enumerate() {
            let fail = || gate_at(index, false, |_, _| Err(Errno::IO.into())).0;
            let check = check_with(&recordings, &fail()).map(drop);
            let start = start_with(&fail()).map(drop);
            let text = |result: Result<(), OutputError>| {
                result.map_err(|error| without_number(&error.to_string()))
            };
            assert_eq!(text(check), text(start), "{step:?}");
        }

        let started = steps_of(&|gate| drop(start_with(gate).unwrap()));
        assert_eq!(started[..checked.len()], checked);
    }
}

/// Changes the directory of the probe when it is about to be removed.
fn check_with_disturbed_cleanup(
    scene: &Scene,
    change: impl Fn(&Path) + Send + Sync + 'static,
) -> OutputError {
    let root = scene.root();
    let gate: Gate = Arc::new(move |step, name| {
        // The final name of the probe is removed last.
        if step == Step::RemoveFile && name == "probe" {
            let probe = names(&root)
                .into_iter()
                .find(|name| name.starts_with(".cam-recorder-check-"));
            change(&root.join(probe.unwrap()));
        }
        Ok(())
    });
    check_with(&scene.recordings(), &gate).unwrap_err()
}

fn retained(error: &OutputError) -> PathBuf {
    let OutputError::Probe(probe) = error else {
        panic!("{error}");
    };
    let retained: Vec<_> = probe.retained().map(path_of).collect();
    let [path] = retained[..] else {
        panic!("{error}");
    };
    assert!(
        error.to_string().starts_with(&format!(
            "Output probe cleanup failed, retained {}: ",
            path.display()
        )),
        "{error}"
    );
    path.to_owned()
}

#[test]
fn the_probe_names_what_it_cannot_remove() {
    let scene = Scene::new();
    let error = check_with_disturbed_cleanup(&scene, |probe| {
        fs::write(probe.join("foreign"), "of another program").unwrap();
    });
    let left = retained(&error);
    assert_eq!(names(&left), ["foreign".to_owned()].into());

    let scene = Scene::new();
    let error = check_with_disturbed_cleanup(&scene, |probe| {
        fs::rename(probe, probe.with_file_name("moved")).unwrap();
        fs::create_dir(probe).unwrap();
    });
    assert_eq!(retained(&error), scene.root().join("moved"));
    assert_eq!(names(&scene.root()).len(), 3, "both directories stay");

    let scene = Scene::new();
    let error = check_with_disturbed_cleanup(&scene, |probe| {
        fs::rename(probe.join("probe"), probe.with_file_name("escaped")).unwrap();
    });
    assert_eq!(retained(&error), scene.root().join("escaped"));

    // Two things remain: the file has a second name, and the directory is not
    // empty.
    let scene = Scene::new();
    let error = check_with_disturbed_cleanup(&scene, |probe| {
        fs::hard_link(probe.join("probe"), probe.with_file_name("second")).unwrap();
        fs::write(probe.join("foreign"), "of another program").unwrap();
    });
    let OutputError::Probe(probe) = &error else {
        panic!("{error}");
    };
    let retained: Vec<_> = probe.retained().collect();
    assert!(
        matches!(retained[..], [Retained::Unknown, Retained::At(_)]),
        "{error}"
    );
    assert_eq!(error.to_string().matches("cleanup failed").count(), 2);
}

#[test]
fn a_name_that_is_taken_after_the_listing_is_not_given() {
    for taken in ["s.h5", "s.incomplete.h5"] {
        let scene = Scene::new();
        let path = scene.run().join(taken);
        let gate: Gate = Arc::new(move |step, name| {
            if step == Step::TryName && name == "s.incomplete.h5" {
                fs::write(&path, "of another program")?;
            }
            Ok(())
        });
        let mut run = RunDirectory::create_with(&scene.recordings(), start(), &gate).unwrap();
        let reservation = run.reserve("s").unwrap();
        assert_eq!(reservation.path(), scene.run().join("s-001.h5"));
        reservation.create().unwrap();
    }
}

#[test]
fn a_probe_that_succeeds_leaves_nothing_behind() {
    let scene = Scene::new();
    let access = check_output(&scene.recordings()).unwrap();
    assert_eq!((access.probed, access.will_create), (scene.root(), true));
    assert_eq!(names(&scene.root()), ["elsewhere".to_owned()].into());
}
