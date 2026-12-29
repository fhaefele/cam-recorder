//! Tests that need a process without the pools or threads of other tests.

use std::{
    env, fs,
    os::{
        linux::net::SocketAddrExt,
        unix::{
            net::{SocketAddr, UnixDatagram},
            process::ExitStatusExt,
        },
    },
    process::{Command, Output},
    thread,
};

use cam_recorder_images::{
    AllocateError, FreeError, SlotWriter, WRITABLE_MEMORY_EXIT_CODE, phases,
};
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

fn timing_process(test: &str, name: &str) {
    let result = Command::new(env::current_exe().unwrap())
        .args(["--exact", &format!("own_process::{test}")])
        .env(ALONE, "1")
        .env("CAM_RECORDER_TIMING", name)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
}

#[test]
fn phase_times_follow_the_last_reference_to_each_mapping() {
    if env::var_os(ALONE).is_some() {
        phases::init();
        let pool = allocate(layout(&[(Camera1, 64, 64, Mono8)]), 1).unwrap();
        let camera_side = connect(&pool);
        camera_side.add_grant(pool.grant().unwrap()).unwrap();
        let last = pool.accept(fill(&camera_side, 6, &[Camera1])).unwrap();
        drop(camera_side);
        drop(pool);
        assert_holds(&last, 6);
        let error = phases::measure("test-failure", Some(3), || Err::<(), _>("private text"));
        assert_eq!(error, Err("private text"));
        drop(last);
        return;
    }

    let name = format!("cam-recorder-pool-test-{}", std::process::id());
    let address = SocketAddr::from_abstract_name(&name).unwrap();
    let input = UnixDatagram::bind_addr(&address).unwrap();
    input.set_nonblocking(true).unwrap();
    timing_process(
        "phase_times_follow_the_last_reference_to_each_mapping",
        &name,
    );
    let mut bytes = [0; 128];
    let mut previous = 0;
    let mut events = Vec::new();
    while let Ok(n) = input.recv(&mut bytes) {
        let line = std::str::from_utf8(&bytes[..n]).unwrap();
        let mut fields = line.strip_suffix('\n').unwrap().splitn(3, '\t');
        let start = fields.next().unwrap().parse::<u64>().unwrap();
        let end = fields.next().unwrap().parse::<u64>().unwrap();
        assert!(start > 0 && start >= previous && end >= start);
        previous = end;
        events.push(fields.next().unwrap().to_owned());
    }
    if cfg!(cam_recorder_timing) {
        assert_eq!(events.len(), 6);
        assert_eq!(events[0], "recorder-populate\t-\tok");
        assert!(matches!(
            events[1].as_str(),
            "recorder-mlock\t-\tok" | "recorder-mlock\t-\terror"
        ));
        assert_eq!(
            events[2..],
            [
                "helper-populate\t-\tok",
                "helper-unmap\t-\tok",
                "test-failure\t3\terror",
                "recorder-unmap\t-\tok"
            ]
        );
    } else {
        assert!(events.is_empty());
    }
}

#[cfg(cam_recorder_timing)]
#[test]
fn phase_times_do_not_wait_for_a_stalled_receiver() {
    use std::{sync::mpsc, time::Duration};

    if env::var_os(ALONE).is_none() {
        let name = format!("cam-recorder-stalled-test-{}", std::process::id());
        return timing_process("phase_times_do_not_wait_for_a_stalled_receiver", &name);
    }
    let name = env::var("CAM_RECORDER_TIMING").unwrap();
    let address = SocketAddr::from_abstract_name(name).unwrap();
    let input = UnixDatagram::bind_addr(&address).unwrap();
    input.set_nonblocking(true).unwrap();
    phases::init();
    phases::measure("connected", None, || Ok::<_, ()>(())).unwrap();
    input.recv(&mut [0; 128]).unwrap();

    // Leave the queue undrained. Close it before joining even on timeout,
    // so a regression to blocking sends cannot hang the test.
    let (done, finished) = mpsc::channel();
    let worker = thread::spawn(move || {
        for _ in 0..4096 {
            let result = phases::measure("stalled", None, || Err::<(), _>("original"));
            assert_eq!(result, Err("original"));
        }
        let _ = done.send(());
    });
    let completed = finished.recv_timeout(Duration::from_secs(5));
    drop(input);
    worker.join().unwrap();
    completed.unwrap();
    assert_eq!(phases::measure("closed", None, || Ok::<_, ()>(7)), Ok(7));
}
