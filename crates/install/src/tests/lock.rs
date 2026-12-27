//! The file that is locked while an installation changes.

use std::{os::unix::fs::MetadataExt, sync::Barrier, thread};

use super::*;

/// As for the first installations at the same time.
#[test]
fn a_lock_that_several_create_at_once_is_the_same_for_all() {
    let directory = TempDir::new().unwrap();
    let disk = Disk::default();
    let start = Barrier::new(4);
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                // All go on after an error, because the others wait for each other.
                let errors: Vec<_> = (0..20_000)
                    .filter_map(|round| {
                        let path = directory.path().join(format!("{round}"));
                        start.wait();
                        disk.open_lock(&path).err()
                    })
                    .collect();
                let (count, first) = (errors.len(), errors.first());
                assert!(first.is_none(), "{count} errors, first {first:?}");
            });
        }
    });
}

/// One process creates or removes the file while others look at it. Whoever is too late
/// every time may give up, but never says that the file belongs to somebody else.
#[test]
fn a_lock_that_comes_and_goes_is_nobody_elses() {
    const ROUNDS: usize = 20_000;
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("lock");
    let disk = Disk::default();
    thread::scope(|scope| {
        let threads: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let mut opened = 0;
                    for round in 0..ROUNDS {
                        match disk.open_lock(&path) {
                            Ok(_) => opened += 1,
                            Err(Error::Busy(_)) => {}
                            Err(error) => panic!("round {round}: {error}"),
                        }
                    }
                    assert!(opened > ROUNDS / 2, "only {opened} of {ROUNDS}");
                })
            })
            .collect();
        while threads.iter().any(|thread| !thread.is_finished()) {
            let _ = fs::remove_file(&path);
        }
    });
}

/// Something is there already, or appears right before the file is created.
#[test]
fn nothing_of_somebody_else_is_used_as_the_lock() {
    type Create = fn(&Path);
    let cases: [(&str, Create); 6] = [
        ("file", |path| fs::write(path, "precious").unwrap()),
        ("directory", |path| fs::create_dir(path).unwrap()),
        ("link to nothing", |path| {
            symlink(path.with_file_name("other"), path).unwrap();
        }),
        ("link to an empty file", |path| {
            let other = path.with_file_name("other");
            fs::write(&other, "").unwrap();
            symlink(other, path).unwrap();
        }),
        ("pipe", |path| {
            let done = Command::new("mkfifo").arg(path).status().unwrap();
            assert!(done.success());
        }),
        ("socket", |path| {
            std::os::unix::net::UnixListener::bind(path).unwrap();
        }),
    ];
    for (what, create) in cases {
        for is_late in [false, true] {
            let directory = TempDir::new().unwrap();
            let path = directory.path().join("lock");
            let disk = if is_late {
                let late = path.clone();
                Disk::new(gate_when(
                    |step, _| step == Step::CreateFile,
                    move || {
                        create(&late);
                        Ok(())
                    },
                ))
            } else {
                create(&path);
                Disk::default()
            };
            let state = || {
                let found = path.symlink_metadata().unwrap();
                (found.ino(), found.mode(), found.len(), found.mtime_nsec())
            };
            let before = (!is_late).then(state);
            let result = disk.open_lock(&path);
            assert!(
                matches!(&result, Err(Error::Unexpected(found)) if *found == path),
                "{what}, late: {is_late}: {result:?}"
            );
            if let Some(before) = before {
                assert_eq!(state(), before, "{what}");
            }
            let is_there = |name| directory.path().join(name).symlink_metadata().is_ok();
            assert_eq!(is_there("other"), what == "link to an empty file", "{what}");
            if what == "file" {
                assert_eq!(fs::read_to_string(&path).unwrap(), "precious");
            }
        }
    }
}

/// The one that another installation creates at the last moment is the same one.
#[test]
fn a_lock_that_another_installation_creates_first_is_used() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("lock");
    let late = path.clone();
    let disk = Disk::new(gate_when(
        |step, _| step == Step::CreateFile,
        move || fs::write(&late, ""),
    ));
    let own = disk.open_lock(&path).unwrap().metadata().unwrap();
    assert_eq!(own.ino(), path.metadata().unwrap().ino());
}

#[test]
fn the_lock_is_reopened_if_another_process_replaced_it_before_locking() {
    let scene = Scene::with_old();
    let path = scene.root().join("lock");
    let disk = Disk::default();
    let old = disk.open_lock(&path).unwrap();
    fs::remove_file(&path).unwrap();
    fs::write(&path, "").unwrap();
    let mut first = Some(old);
    let lock = scene
        .installation()
        .lock_with(|path| match first.take() {
            Some(file) => Ok(file),
            None => disk.open_lock(path),
        })
        .unwrap();
    assert_eq!(
        lock.0.metadata().unwrap().ino(),
        path.metadata().unwrap().ino()
    );
    assert!(matches!(scene.installation().repair(), Err(Error::Busy(_))));
}
