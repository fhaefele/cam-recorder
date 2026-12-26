//! The end of a run that recorded nothing.

use std::{
    fs::{self, Permissions},
    os::unix::fs::PermissionsExt as _,
};

use rustix::{io::Errno, process::geteuid};
use sha2::{Digest as _, Sha256};

use super::*;
use crate::{
    KeptReason, Removal, RemovalError,
    directory::{Directory, open_gate},
};

/// A run with an empty log and settings.
fn unused_run(scene: &Scene, gate: &Gate) -> RunDirectory {
    let mut run = RunDirectory::create_with(&scene.recordings(), start(), gate).unwrap();
    drop(run.create_log().unwrap());
    run.save_settings(0, SETTINGS[0]).unwrap();
    run
}

fn remove(run: RunDirectory) -> Result<Removal, RemovalError> {
    run.remove_unused(Some(Sha256::digest(b"").into()))
}

fn assert_complete(scene: &Scene) {
    assert_eq!(
        names(&scene.run()),
        ["effective-session.toml", "runtime.jsonl"]
            .map(str::to_owned)
            .into()
    );
}

/// Linux adds these words to the path of a directory that is gone.
#[test]
fn a_directory_whose_name_ends_in_deleted_is_usable() {
    let scene = Scene::new();
    let recordings = scene.root().join("trial (deleted)");
    let mut run = RunDirectory::create_with(&recordings, start(), &open_gate()).unwrap();
    drop(run.reserve("s").unwrap());
    let removal = run.remove_unused(None).unwrap();
    assert!(matches!(removal, Removal::Removed), "{removal:?}");
}

#[test]
fn an_unused_run_that_cannot_be_removed_completely_keeps_its_log() {
    let scene = Scene::new();
    let gate: Gate = Arc::new(|step, name| match step {
        Step::RemoveFile if name == "runtime.jsonl" => Err(Errno::ACCESS.into()),
        _ => Ok(()),
    });
    let mut run = RunDirectory::create_with(&scene.recordings(), start(), &gate).unwrap();
    drop(run.create_log().unwrap());
    run.save_settings(0, SETTINGS[0]).unwrap();
    let nothing = <sha2::Sha256 as sha2::Digest>::digest(b"").into();
    let error = run.remove_unused(Some(nothing)).unwrap_err();
    assert!(
        error.to_string().starts_with(&format!(
            "Could not finish cleaning up {}: ",
            scene.run().display()
        )),
        "{error}"
    );
    assert_eq!(names(&scene.run()), ["runtime.jsonl".to_owned()].into());

    // Nothing is removed if the first removal fails already.
    let mut run =
        RunDirectory::create_with(&scene.recordings(), start() + Duration::from_secs(1), &gate)
            .unwrap();
    drop(run.create_log().unwrap());
    let removal = run.remove_unused(Some(nothing)).unwrap();
    assert!(matches!(removal, Removal::Kept(KeptReason::Failed(_))));
}

#[test]
fn nothing_is_removed_if_a_directory_is_read_only() {
    if geteuid().is_root() {
        return;
    }
    for read_only in [Scene::recordings, Scene::run] {
        let scene = Scene::new();
        let run = unused_run(&scene, &open_gate());
        let path = read_only(&scene);
        fs::set_permissions(&path, Permissions::from_mode(0o555)).unwrap();
        let removal = remove(run);
        fs::set_permissions(&path, Permissions::from_mode(0o755)).unwrap();
        assert!(
            matches!(removal, Ok(Removal::Kept(KeptReason::Failed(_)))),
            "{removal:?}"
        );
        assert_complete(&scene);
    }
}

/// Its rights are a reason to keep it, also when there is nothing in it.
#[test]
fn an_empty_run_that_became_read_only_is_kept() {
    if geteuid().is_root() {
        return;
    }
    let scene = Scene::new();
    let run = RunDirectory::create(&scene.recordings(), start()).unwrap();
    fs::set_permissions(scene.run(), Permissions::from_mode(0o555)).unwrap();
    let removal = run.remove_unused(None);
    assert!(
        matches!(removal, Ok(Removal::Kept(KeptReason::Failed(_)))),
        "{removal:?}"
    );
    assert!(scene.run().is_dir());
}

/// A program that collects finished recordings leaves nothing of them behind.
#[test]
fn a_run_that_created_a_segment_is_kept() {
    let finishes: [fn(SegmentFile, &Scene); 2] = [
        |segment, scene| {
            let published = segment.publish().unwrap();
            fs::rename(published, scene.root().join("collected.h5")).unwrap();
        },
        |segment, _| fs::remove_file(segment.incomplete_path()).unwrap(),
    ];
    for finish in finishes {
        let scene = Scene::new();
        let mut run = unused_run(&scene, &open_gate());
        finish(run.reserve("s").unwrap().create().unwrap(), &scene);
        let removal = remove(run).unwrap();
        assert!(matches!(removal, Removal::Kept(KeptReason::Recorded)));
        assert_complete(&scene);
    }
}

#[test]
fn a_run_is_kept_while_a_segment_can_still_be_created() {
    let scene = Scene::new();
    let mut run = unused_run(&scene, &open_gate());
    let reservation = run.reserve("s").unwrap();
    let Ok(Removal::Kept(reason)) = remove(run) else {
        panic!("the run is still needed");
    };
    assert_eq!(
        reason.to_string(),
        "the name of a recording is still reserved in it"
    );
    assert_complete(&scene);
    reservation.create().unwrap().publish().unwrap();

    let scene = Scene::new();
    let mut run = unused_run(&scene, &open_gate());
    let rejected = run.reserve("s").unwrap();
    run.release(rejected);
    assert!(matches!(remove(run), Ok(Removal::Removed)));
}

/// The files of the run that this process has open.
fn open_files(run: &Path) -> Vec<PathBuf> {
    fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| fs::read_link(entry.unwrap().path()).ok())
        .filter(|path| path.parent() == Some(run))
        .collect()
}

/// A network file system keeps a file whose name is removed while it is open
/// under a hidden name, which would keep the directory.
#[test]
fn files_are_closed_before_their_names_are_removed() {
    let scene = Scene::new();
    let path = scene.run();
    let removing = Arc::new(AtomicUsize::new(0));
    let removals = Arc::clone(&removing);
    let gate: Gate = Arc::new(move |step, name| {
        let is_own = name == "runtime.jsonl" || name == "effective-session.toml";
        if step == Step::RemoveFile && is_own {
            removals.fetch_add(1, Ordering::Relaxed);
            assert_eq!(open_files(&path), Vec::<PathBuf>::new());
        }
        Ok(())
    });
    let run = unused_run(&scene, &gate);
    // The temporary name of the settings is not kept alive either.
    assert_eq!(
        BTreeSet::from_iter(open_files(&scene.run())),
        ["effective-session.toml", "runtime.jsonl"]
            .map(|name| scene.run().join(name))
            .into()
    );
    assert!(matches!(remove(run), Ok(Removal::Removed)));
    assert_eq!(removing.load(Ordering::Relaxed), 2);
}

#[test]
fn a_file_that_changes_during_the_removal_is_kept() {
    let scene = Scene::new();
    let log = scene.run().join("runtime.jsonl");
    let gate: Gate = Arc::new(move |step, name| {
        if step == Step::RemoveFile && name == "runtime.jsonl" {
            fs::write(&log, "written late")?;
        }
        Ok(())
    });
    let error = remove(unused_run(&scene, &gate)).unwrap_err();
    assert!(error.to_string().contains(scene.run().to_str().unwrap()));
    let log = scene.run().join("runtime.jsonl");
    assert_eq!(fs::read(log).unwrap(), b"written late");
}

/// Somebody else is at work in the directory.
#[test]
fn a_file_that_disappears_during_the_removal_keeps_the_rest() {
    let scene = Scene::new();
    let (settings, saved) = (
        scene.run().join("effective-session.toml"),
        scene.root().join("saved"),
    );
    let gate: Gate = Arc::new(move |step, name| {
        if step == Step::RemoveFile && name == "effective-session.toml" {
            fs::rename(&settings, &saved)?;
        }
        Ok(())
    });
    let removal = remove(unused_run(&scene, &gate));
    assert!(
        matches!(removal, Ok(Removal::Kept(KeptReason::Failed(_)))),
        "{removal:?}"
    );
    assert_eq!(names(&scene.run()), ["runtime.jsonl".to_owned()].into());

    let scene = Scene::new();
    let (log, saved) = (
        scene.run().join("runtime.jsonl"),
        scene.root().join("saved"),
    );
    let gate: Gate = Arc::new(move |step, name| {
        if step == Step::RemoveFile && name == "runtime.jsonl" {
            fs::rename(&log, &saved)?;
        }
        Ok(())
    });
    assert!(remove(unused_run(&scene, &gate)).is_err());
    assert!(scene.run().is_dir());
}

/// The size is the same, so only the time tells.
#[test]
fn settings_that_are_edited_during_the_removal_keep_the_whole_run() {
    let scene = Scene::new();
    let settings = scene.run().join("effective-session.toml");
    let edited = SETTINGS[0].replace("first", "other");
    let (path, content) = (settings.clone(), edited.clone());
    let gate: Gate = Arc::new(move |step, name| {
        if step == Step::RemoveFile && name == "effective-session.toml" {
            // Some systems only count the time in steps of up to 10 ms.
            std::thread::sleep(Duration::from_millis(30));
            fs::write(&path, &content)?;
        }
        Ok(())
    });
    let removal = remove(unused_run(&scene, &gate)).unwrap();
    assert!(matches!(removal, Removal::Kept(KeptReason::Failed(_))));
    assert_complete(&scene);
    assert_eq!(fs::read_to_string(settings).unwrap(), edited);
}

#[test]
fn a_file_is_only_reopened_by_a_name_that_leads_to_it() {
    let scene = Scene::new();
    let nearest = Directory::open_nearest(&scene.elsewhere(), &open_gate()).unwrap();
    let directory = nearest.directory;
    let file = fs::File::open(scene.precious()).unwrap();
    assert!(directory.reopen_file("precious", &file).is_ok());
    fs::rename(scene.precious(), scene.root().join("aside")).unwrap();
    fs::write(scene.precious(), "another file").unwrap();
    assert!(directory.reopen_file("precious", &file).is_err());
}

#[test]
fn the_removal_of_a_run_is_synced() {
    let scene = Scene::new();
    let (gate, steps) = gate_that_records();
    assert!(matches!(
        remove(unused_run(&scene, &gate)),
        Ok(Removal::Removed)
    ));
    let steps = steps.lock().unwrap();
    assert_eq!(
        steps[steps.len() - 2..],
        [
            (Step::RemoveDirectory, RUN.to_owned()),
            (Step::SyncDirectory, "recordings".to_owned())
        ]
    );
}
