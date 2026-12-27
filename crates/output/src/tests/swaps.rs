use std::{
    fs::{self, Permissions},
    os::unix::fs::{PermissionsExt as _, symlink},
    sync::atomic::Ordering,
};

use rustix::process::geteuid;

use super::*;

/// Moves the directory at `path` away, if it exists, and puts a link to
/// `target` in its place.
fn replace_with_link(path: &Path, target: &Path) {
    if fs::symlink_metadata(path).is_ok_and(|found| found.is_dir()) {
        fs::rename(path, path.with_file_name("moved")).unwrap();
        symlink(target, path).unwrap();
    }
}

/// Runs a session per step and calls `swap` before that step.
fn swap_at_every_step(swap: impl Fn(&Scene, Step, &OsStr) + Send + Sync + Copy + 'static) {
    for index in 0.. {
        let scene = Arc::new(Scene::new());
        let shared = Arc::clone(&scene);
        let (gate, count) = gate_at(index, false, move |step, name| {
            swap(&shared, step, name);
            Ok(())
        });
        record(&scene.recordings(), &gate, || ());
        if count.load(Ordering::Relaxed) <= index {
            break;
        }
        scene.assert_elsewhere_untouched(&format!("step {index}"));
    }
}

#[test]
fn a_link_in_place_of_a_directory_is_never_followed() {
    swap_at_every_step(|scene, _, _| {
        replace_with_link(&scene.root().join("data"), &scene.elsewhere());
    });
    swap_at_every_step(|scene, _, _| {
        replace_with_link(&scene.recordings(), &scene.elsewhere());
    });
    swap_at_every_step(|scene, _, _| replace_with_link(&scene.run(), &scene.elsewhere()));
    swap_at_every_step(|scene, step, name| {
        for parent in [scene.root(), scene.root().join("data"), scene.recordings()] {
            if parent.is_dir() {
                let probe = names(&parent)
                    .into_iter()
                    .find(|name| name.starts_with(".cam-recorder-check-"));
                if let Some(probe) = probe {
                    replace_with_link(&parent.join(probe), &scene.elsewhere());
                }
            }
        }
        // The directories that are only created now.
        if step == Step::CreateDirectory {
            let _ = symlink(scene.elsewhere(), scene.root().join(name));
        }
    });
}

/// Puts a link to a precious file under every name just before it is used.
#[test]
fn a_link_in_place_of_a_file_is_never_followed_or_replaced() {
    swap_at_every_step(|scene, _, name| {
        let path = scene.run().join(name);
        if scene.run().is_dir() {
            if fs::symlink_metadata(&path).is_ok() {
                fs::rename(&path, path.with_file_name("moved")).unwrap();
            }
            symlink(scene.precious(), path).unwrap();
        }
    });
}

/// Like the test above for the steps that create a name, where the link must
/// also survive.
#[test]
fn a_name_that_appears_in_the_last_moment_is_kept() {
    for (wanted, name) in [
        (Step::CreateFile, "runtime.jsonl"),
        (Step::CreateFile, "effective-session.toml.incomplete"),
        (Step::Link, "effective-session.toml"),
        (Step::CreateFile, "finished.incomplete.h5"),
        (Step::Link, "finished.h5"),
    ] {
        for dangling in [false, true] {
            let scene = Scene::new();
            let link = scene.run().join(name);
            let target = if dangling {
                scene.elsewhere().join("missing")
            } else {
                scene.precious()
            };
            let (path, to) = (link.clone(), target.clone());
            let gate: Gate = Arc::new(move |step, used| {
                if step == wanted && used == name {
                    symlink(&to, &path).unwrap();
                }
                Ok(())
            });
            let session = record(&scene.recordings(), &gate, || ());
            assert_eq!(fs::read_link(&link).unwrap(), target, "{name}");
            scene.assert_elsewhere_untouched(name);
            let failed = [
                session.log.unwrap().is_err(),
                session.settings[0].is_err(),
                !matches!(session.finished, Some(Ok(Ok(_)))),
            ];
            assert_eq!(failed.iter().filter(|failed| **failed).count(), 1, "{name}");
        }
    }
}

#[test]
fn a_run_directory_replaced_while_it_is_created_is_refused() {
    let scene = Scene::new();
    let run = scene.run();
    let gate: Gate = Arc::new(move |step, name| {
        if step == Step::OpenDirectory && name == RUN {
            fs::rename(&run, run.with_file_name("moved")).unwrap();
            fs::create_dir(&run).unwrap();
        }
        Ok(())
    });
    let error = RunDirectory::create_with(&scene.recordings(), start(), &gate)
        .err()
        .unwrap();
    assert!(
        error
            .to_string()
            .contains("moved or replaced by another program"),
        "{error}"
    );
    // The path of the new directory leads to the one of the other program now.
    let OutputError::Run { retained, .. } = &error else {
        panic!("{error}");
    };
    assert_eq!(*retained, [Retained::Unknown]);
    assert_eq!(
        names(&scene.recordings()),
        ["moved".to_owned(), RUN.to_owned()].into(),
        "neither directory is removed"
    );
}

#[test]
fn a_new_directory_that_cannot_be_examined_is_named() {
    if geteuid().is_root() {
        return;
    }
    let scene = Scene::new();
    let recordings = scene.recordings();
    let gate: Gate = Arc::new(move |step, name| {
        if step == Step::OpenDirectory && name == RUN {
            fs::set_permissions(&recordings, Permissions::from_mode(0o000))?;
        }
        Ok(())
    });
    let created = RunDirectory::create_with(&scene.recordings(), start(), &gate);
    fs::set_permissions(scene.recordings(), Permissions::from_mode(0o755)).unwrap();
    let Some(OutputError::Run { retained, .. }) = created.err() else {
        panic!("the run directory cannot be opened");
    };
    assert_eq!(retained, [Retained::At(scene.run())]);
    assert!(scene.run().is_dir());
}
