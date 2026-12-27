//! The program as the recorder starts it. With the SDK it would open a board.
#![cfg(not(feature = "sdk"))]

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{OpenRequest, RequestedCamera};
use cam_recorder_camera_supervisor::{CameraProgram, Event, Exit, Limits, Supervisor};
use cam_recorder_config::{CameraSettings, Hardware};
use cam_recorder_model::{CameraName, PixelFormat, ReadoutRegion};

/// The installer asks for this, without a socket.
#[test]
fn it_tells_its_version_without_a_recorder() {
    let mut program = Command::new(env!("CARGO_BIN_EXE_cam-recorder-framegrabber"));
    let output = program.arg("--version").stdin(Stdio::null()).output();
    let output = output.unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    let mut lines = text.lines();
    let first = concat!("cam-recorder-framegrabber ", env!("CARGO_PKG_VERSION"));
    assert_eq!(lines.next(), Some(first));
    // Nobody may take this program for one that can open cameras.
    assert!(lines.all(|line| !line.starts_with("sdk")), "{text}");
}

#[test]
fn it_refuses_to_open_cameras_and_ends_in_order() {
    let camera = RequestedCamera {
        hardware_id: "synthetic-camera".to_owned(),
        settings: CameraSettings {
            readout_region: ReadoutRegion::new(0, 0, 64, 32).unwrap(),
            exposure_time_us: 500.0,
            gain_db: 0.0,
            black_level: 0.0,
            gamma: 1.0,
            reverse_horizontal: false,
            reverse_vertical: false,
        },
    };
    let request = OpenRequest {
        hardware: Hardware {
            board_serial: "synthetic-board".to_owned(),
            frame_rate_hz: 60.0,
            pulse_width_us: 100.0,
            frame_trigger_output_enabled: false,
        },
        pixel_format: PixelFormat::Mono8,
        cameras: [(CameraName::Camera1, camera)].into(),
        front_gpio_board_index: 0,
    };
    // Without the SDK, the vendor's tool must not reach a board either.
    let sdk = tempfile::tempdir().unwrap();
    let tool = sdk.path().join("bin/impl/gpioTool");
    fs::create_dir_all(tool.parent().unwrap()).unwrap();
    fs::write(&tool, "#!/bin/sh\ntouch \"$0.ran\"\necho '0: se,pu,ni'\n").unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    let program = CameraProgram {
        path: env!("CARGO_BIN_EXE_cam-recorder-framegrabber").into(),
        environment: vec![("BASLER_FG_SDK_DIR".into(), sdk.path().into())],
        ..CameraProgram::default()
    };
    let device = tempfile::NamedTempFile::new().unwrap();
    let mut supervisor = Supervisor::new(program, device.path(), Limits::default()).unwrap();
    let mut process = supervisor.start().unwrap();
    process.open(request).unwrap();
    let event = process.next(Instant::now() + Duration::from_secs(30));
    let Ok(Some(Event::Opened(Err(error)))) = event else {
        panic!("unexpected {event:?}");
    };
    let text = error.to_string();
    assert!(
        text.contains("built without the Framegrabber SDK"),
        "{text}"
    );
    let end = process.finish();
    assert!(matches!(end.exit, Exit::Reason(_)), "{:?}", end.exit);
    assert!(!tool.with_file_name("gpioTool.ran").exists());
}
