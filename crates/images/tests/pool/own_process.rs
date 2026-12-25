//! Tests that need a process without the pools or threads of other tests.

use std::{env, fs, process::Command, thread};

use cam_recorder_images::AllocateError;
use cam_recorder_model::{CameraName::Camera1, PixelFormat::Mono8};
use rustix::process::{Resource, Rlimit, setrlimit};

use crate::synthetic::{allocate, layout};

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
