//! Tests that need a process without the pools or threads of other tests.

use std::{
    env, fs, io,
    os::unix::process::ExitStatusExt,
    process::{Command, Output},
    thread,
};

use cam_recorder_images::{AllocateError, SlotWriter};
use cam_recorder_model::{CameraName::Camera1, PixelFormat::Mono8};
use rustix::process::{DumpableBehavior, Resource, Rlimit, set_dumpable_behavior, setrlimit};

use crate::synthetic::{allocate, connect, layout};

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

/// From now on, the system answers this call of this thread with "out of
/// memory". `third` limits that to calls with this third argument.
fn refuse(call: libc::c_long, third: Option<libc::c_int>) {
    const NUMBER: u32 = 0;
    const THIRD_ARGUMENT: u32 = 32;
    let step = |code: u32, k, jt, jf| libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let load = |offset| step(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, offset, 0, 0);
    let unless_equal = |value, skipped| {
        let code = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
        step(code, value, 0, skipped)
    };
    let answer = |value| step(libc::BPF_RET | libc::BPF_K, value, 0, 0);
    let mut program = match third {
        Some(third) => vec![
            load(NUMBER),
            unless_equal(call as u32, 3),
            load(THIRD_ARGUMENT),
            unless_equal(third as u32, 1),
        ],
        None => vec![load(NUMBER), unless_equal(call as u32, 1)],
    };
    program.push(answer(libc::SECCOMP_RET_ERRNO | libc::ENOMEM as u32));
    program.push(answer(libc::SECCOMP_RET_ALLOW));
    let program = libc::sock_fprog {
        len: program.len() as u16,
        filter: program.as_mut_ptr(),
    };
    // SAFETY: The kernel copies the program, which is valid during the call. It
    // only makes system calls fail.
    let done = unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
            && libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &raw const program,
            ) == 0
    };
    assert!(done, "{}", io::Error::last_os_error());
}

/// Ends the use of a slot between two other open ones while the system does not
/// make it read-only.
fn assert_ends_process(name: &str, end: impl FnOnce(SlotWriter)) {
    let output = output_of(name, || {
        // No crash report for an end that is expected.
        set_dumpable_behavior(DumpableBehavior::NotDumpable).unwrap();
        let pool = allocate(layout(&[(Camera1, 64, 64, Mono8)]), 3).unwrap();
        let camera_side = connect(&pool);
        let [_first, second, _third] = [(); 3].map(|()| {
            camera_side.add_grant(pool.grant().unwrap()).unwrap();
            camera_side.begin().unwrap()
        });
        refuse(libc::SYS_mprotect, Some(libc::PROT_READ));
        end(second);
    });
    let Some(output) = output else { return };
    let messages = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.signal(), Some(libc::SIGABRT), "{messages}");
    assert!(
        messages.contains("cannot make image memory read-only: Cannot allocate memory"),
        "{messages}"
    );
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
fn a_pool_that_stays_mapped_is_read_only() {
    in_own_process("a_pool_that_stays_mapped_is_read_only", || {
        let pool = allocate(layout(&[(Camera1, 64, 64, Mono8)]), 3).unwrap();
        let camera_side = connect(&pool);
        camera_side.add_grant(pool.grant().unwrap()).unwrap();
        std::mem::forget(camera_side.begin().unwrap());
        let writable = || {
            fs::read_to_string("/proc/self/maps")
                .unwrap()
                .lines()
                .filter(|area| area.contains("/memfd:cam-recorder-images") && area.contains(" rw"))
                .count()
        };
        assert_eq!(writable(), 1);
        refuse(libc::SYS_munmap, None);
        drop(camera_side);
        assert_eq!(writable(), 0);
    });
}
