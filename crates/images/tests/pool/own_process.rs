//! Tests that need a process without the pools or threads of other tests.

use std::{
    env, fs,
    os::unix::process::ExitStatusExt,
    process::{Command, Output},
    thread,
};

use cam_recorder_images::{AllocateError, FreeError, SlotWriter, WRITABLE_MEMORY_EXIT_CODE};
use cam_recorder_model::{CameraName::Camera1, PixelFormat::Mono8};
use rustix::process::{DumpableBehavior, Resource, Rlimit, set_dumpable_behavior, setrlimit};

use crate::{
    synthetic::{allocate, assert_holds, connect, fill, layout},
    system_calls::{Answer, Rule, answer_calls, refuse},
};

const ALONE: &str = "CAM_RECORDER_IMAGES_TEST_ALONE";

/// Starts the test program again for one test of this module, which then runs
/// `test`. Only the first process gets the output of the second.
fn output_of(name: &str, test: impl FnOnce()) -> Option<Output> {
    if env::var_os(ALONE).is_some() {
        test();
        return None;
    }
    let output = Command::new(env::current_exe().unwrap())
        .args(["--exact", &format!("own_process::{name}")])
        .env(ALONE, "1")
        .output()
        .unwrap();
    Some(output)
}

fn in_own_process(name: &str, test: impl FnOnce()) {
    let Some(output) = output_of(name, test) else {
        return;
    };
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_system_without_free_threads_gives_an_error() {
    in_own_process("a_system_without_free_threads_gives_an_error", || {
        let none = Rlimit {
            current: Some(1),
            maximum: Some(1),
        };
        setrlimit(Resource::Nproc, none).unwrap();
        if thread::Builder::new().spawn(|| ()).is_ok() {
            // The limit does not apply to the administrator.
            return;
        }
        let error = allocate(layout(&[(Camera1, 64, 64, Mono8)]), 3).unwrap_err();
        assert!(matches!(error, AllocateError::System { .. }), "{error:?}");
        let areas = fs::read_to_string("/proc/self/maps").unwrap();
        assert!(!areas.contains("/memfd:cam-recorder-images"), "{areas}");
    });
}

/// Ends the use of a slot between two other open ones while the system does not
/// make it read-only.
///
/// Every system call after that, except the one that ends the process, ends it in
/// another way. The end can therefore not wait for anything.
fn assert_ends_process(name: &str, end: impl FnOnce(SlotWriter)) {
    let output = output_of(name, || {
        // No crash report if this fails.
        set_dumpable_behavior(DumpableBehavior::NotDumpable).unwrap();
        let pool = allocate(layout(&[(Camera1, 64, 64, Mono8)]), 3).unwrap();
        let camera_side = connect(&pool);
        let [_first, second, _third] = [(); 3].map(|()| {
            camera_side.add_grant(pool.grant().unwrap()).unwrap();
            camera_side.begin().unwrap()
        });
        let read_only = Rule {
            call: libc::SYS_mprotect,
            third: Some(libc::PROT_READ),
            answer: Answer::OutOfMemory,
        };
        let exit = Rule {
            call: libc::SYS_exit_group,
            third: None,
            answer: Answer::Usual,
        };
        answer_calls(&[read_only, exit], Answer::End);
        end(second);
    });
    let Some(output) = output else { return };
    assert_eq!(output.status.signal(), None);
    assert_eq!(output.status.code(), Some(WRITABLE_MEMORY_EXIT_CODE));
}

#[test]
fn a_dropped_writer_that_cannot_be_closed_ends_the_process() {
    assert_ends_process(
        "a_dropped_writer_that_cannot_be_closed_ends_the_process",
        |slot| drop(slot),
    );
}

#[test]
fn a_finished_writer_that_cannot_be_closed_ends_the_process() {
    assert_ends_process(
        "a_finished_writer_that_cannot_be_closed_ends_the_process",
        |slot| {
            let _filled = slot.finish();
        },
    );
}

#[test]
fn a_pool_that_cannot_be_freed_comes_back() {
    let pool = allocate(layout(&[(Camera1, 64, 64, Mono8)]), 3).unwrap();
    let id = pool.id();
    // Only this thread cannot free it.
    let error = thread::spawn(|| {
        refuse(libc::SYS_munmap);
        pool.free().unwrap_err()
    })
    .join()
    .unwrap();
    assert_eq!(error.to_string(), "cannot free 12288 B of image memory");
    let FreeError::System { pool, .. } = error else {
        panic!("{error:?}");
    };

    assert_eq!(pool.id(), id);
    let camera_side = connect(&pool);
    camera_side.add_grant(pool.grant().unwrap()).unwrap();
    let lease = pool.accept(fill(&camera_side, 6, &[Camera1])).unwrap();
    assert_holds(&lease, 6);
    drop(lease);
    pool.free().unwrap();
}

/// The recorder takes the end of the camera side for free memory without open
/// slots.
fn assert_ends_with_its_camera_side(name: &str, open_slot: bool) {
    let output = output_of(name, || {
        let pool = allocate(layout(&[(Camera1, 64, 64, Mono8)]), 3).unwrap();
        let camera_side = connect(&pool);
        if open_slot {
            camera_side.add_grant(pool.grant().unwrap()).unwrap();
            std::mem::forget(camera_side.begin().unwrap());
        }
        refuse(libc::SYS_munmap);
        drop(camera_side);
    });
    let Some(output) = output else { return };
    assert_eq!(output.status.code(), Some(WRITABLE_MEMORY_EXIT_CODE));
}

#[test]
fn a_camera_side_that_cannot_be_freed_ends_the_process() {
    assert_ends_with_its_camera_side("a_camera_side_that_cannot_be_freed_ends_the_process", false);
}

#[test]
fn a_camera_side_that_stays_open_ends_the_process() {
    assert_ends_with_its_camera_side("a_camera_side_that_stays_open_ends_the_process", true);
}

#[test]
fn a_recorder_that_cannot_free_its_pool_goes_on() {
    in_own_process("a_recorder_that_cannot_free_its_pool_goes_on", || {
        let pool = allocate(layout(&[(Camera1, 64, 64, Mono8)]), 3).unwrap();
        refuse(libc::SYS_munmap);
        refuse(libc::SYS_mprotect);
        let error = pool.free().unwrap_err();
        assert!(matches!(error, FreeError::System { .. }), "{error:?}");
        drop(error);
    });
}
