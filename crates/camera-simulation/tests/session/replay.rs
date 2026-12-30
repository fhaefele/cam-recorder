//! Use the ordinary session writer to prepare two tiny HDF5 sources with
//! independent pulse numbers, then read the debug driver's borrowed images.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use cam_recorder_camera_process::{CameraDriver, Cameras, CapturedImage};
use cam_recorder_camera_protocol::OpenRequest;
use cam_recorder_camera_simulation::{SimulatedDriver, inspect_sources};
use cam_recorder_config::DeclaredSession;
use cam_recorder_model::{CameraName, PixelFormat, ReadoutRegion};
use cam_recorder_recording::{Recording, Samples};
use cam_recorder_requests::StopCause;

use crate::rig::Setup;

#[test]
fn replay_loops_both_clips_in_order_on_all_cameras_and_refuses_a_changed_input() {
    let setup = Setup {
        cameras: 4,
        pixel_format: PixelFormat::Mono8,
        is_equal: true,
        pre: 1,
        post: 2,
        ..Setup::default()
    };
    let done = setup.clone().run(|operator| {
        operator.record();
        operator.wait_for("publication-continuity");
        operator.press();
        operator.wait_for("writer-complete");
        operator.stop(StopCause::CtrlC);
    });
    done.assert_sound();
    let paths: Vec<PathBuf> = done.outcome.recordings.iter().map(PathBuf::from).collect();
    assert_eq!(paths.len(), 2);
    let sources = inspect_sources(&paths).unwrap();
    for source in &sources {
        assert_eq!((source.cameras, source.width, source.height), (4, 40, 20));
        assert_eq!((source.frames, source.selected, source.start), (3, 3, 0));
        assert_eq!(source.bytes, 4 * 3 * 40 * 20);
    }
    let inputs: Vec<_> = paths
        .iter()
        .cloned()
        .zip(sources.into_iter().map(|s| s.id))
        .collect();
    let directory = paths[0].parent().unwrap();
    let text = setup
        .toml(directory)
        .replace("SYN-BOARD", "synthetic-board")
        .replace("SYN-", "synthetic-");
    let session = DeclaredSession::parse(text.as_bytes())
        .unwrap()
        .with_directory(directory)
        .unwrap();
    let mut request = OpenRequest::from(session.settings());
    // Slow the clock to keep ample headroom even on a busy test machine.
    request.hardware.frame_rate_hz = 25.0;
    let driver = || SimulatedDriver::debug(4, inputs.clone()).unwrap();
    let mut wrong = request.clone();
    wrong
        .cameras
        .get_mut(&CameraName::Camera2)
        .unwrap()
        .settings
        .readout_region = ReadoutRegion::new(0, 0, 40, 16).unwrap();
    assert!(driver().open(&wrong).is_err());
    let mut stale = inputs.clone();
    stale[1].1 = stale[0].1.clone();
    let failure = SimulatedDriver::debug(4, stale)
        .unwrap()
        .open(&request)
        .unwrap_err();
    assert!(failure.released.unwrap().outputs_are_safe());
    assert!(failure.error.to_string().contains("changed"));
    let recordings = paths
        .iter()
        .map(|p| Recording::open(p).unwrap())
        .collect::<Vec<_>>();
    let (survey, found) = driver().survey().unwrap();
    assert_eq!(found.cameras.len(), 4);
    let (cameras, _) = SimulatedDriver::configure(survey, &request).unwrap();
    cameras.start_acquisition().unwrap();
    cameras.start_triggers().unwrap();
    for position in 0..7 {
        let clip = &recordings[(position / 3) % 2];
        for (index, camera) in CameraName::ALL.into_iter().enumerate() {
            let frame = cameras
                .wait_image(camera, Instant::now() + Duration::from_secs(5))
                .unwrap()
                .unwrap();
            assert_eq!(frame.facts().number, position as u64 + 1);
            let Samples::Eight(expected) = clip.read_image(index, (position % 3) as u64).unwrap()
            else {
                panic!("expected Mono8");
            };
            assert_eq!(frame.pixels(), expected);
            frame.release().unwrap();
        }
    }
    cameras.stop_triggers().unwrap();
    cameras.stop_acquisition().unwrap();
    cameras.close().unwrap();
}

#[test]
fn replay_refuses_an_invalid_file_instead_of_skipping_it() {
    let input =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../recording/tests/data/dropped-frame.h5");
    assert!(
        inspect_sources(&[input])
            .unwrap_err()
            .contains("valid recording")
    );
}
