//! Tests that need a process without the pools or threads of other tests.

use std::{
    env, fs,
    os::unix::net::UnixStream,
    process::Command,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    thread,
};

use cam_recorder_images::CameraPool;
use cam_recorder_model::{CameraName::Camera1, PixelFormat::Mono8};

use crate::synthetic::{allocate, assert_holds, connect, fill, layout};

const ALONE: &str = "CAM_RECORDER_IMAGES_TEST_ALONE";

/// Starts the test program again for one test of this module, which then runs
/// `test`.
fn in_own_process(name: &str, test: impl FnOnce()) {
    if env::var_os(ALONE).is_some() {
        return test();
    }
    let output = Command::new(env::current_exe().unwrap())
        .args(["--exact", &format!("own_process::{name}")])
        .env(ALONE, "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Whether each mapped part of any pool in this process is writable.
fn pool_access() -> Vec<bool> {
    fs::read_to_string("/proc/self/maps")
        .unwrap()
        .lines()
        .filter(|line| line.contains("/memfd:cam-recorder-images"))
        .map(|line| line.split_whitespace().nth(1).unwrap().contains('w'))
        .collect()
}

#[test]
fn taking_over_a_pool_never_opens_a_retained_slot() {
    in_own_process("taking_over_a_pool_never_opens_a_retained_slot", || {
        // Large enough that mapping it takes much longer than one look.
        let pool = allocate(layout(&[(Camera1, 4096, 1024, Mono8)]), 128).unwrap();
        let camera_side = connect(&pool);
        camera_side.add_grant(pool.grant().unwrap()).unwrap();
        let kept = pool.accept(fill(&camera_side, 11, &[Camera1])).unwrap();
        drop(camera_side);
        pool.reclaim_granted();

        let (recorder, camera) = UnixStream::pair().unwrap();
        pool.send_to(&recorder).unwrap();
        let (looks, done) = (AtomicUsize::new(0), AtomicBool::new(false));
        let writable = thread::scope(|scope| {
            let watcher = scope.spawn(|| {
                assert_eq!(pool_access(), [false], "only the recorder's side");
                let mut writable = 0;
                while !done.load(SeqCst) {
                    writable += usize::from(pool_access().contains(&true));
                    looks.fetch_add(1, SeqCst);
                }
                writable
            });
            while looks.load(SeqCst) == 0 {
                thread::yield_now();
            }
            let started = looks.load(SeqCst);
            let camera_side = CameraPool::receive_from(&camera).unwrap();
            let ended = looks.load(SeqCst);
            done.store(true, SeqCst);
            assert!(ended > started + 2, "the watcher was too slow");
            assert!(camera_side.begin().is_err());
            watcher.join().unwrap()
        });
        assert_eq!(writable, 0, "looks that found a writable slot");
        assert_holds(&kept, 11);
    });
}
