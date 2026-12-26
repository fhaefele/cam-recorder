//! The messages have what the budget and the events of a session need.

use std::collections::BTreeMap;

use cam_recorder_budget::Budget;
use cam_recorder_camera_protocol::{
    CaptureFault, FailedImage, FromCameras, ImageStatus, OpenRequest, Opened, RequestedCamera,
    ToCameras,
};
use cam_recorder_camera_simulation::{BUFFERS, Incident, Script, TRANSFER_ERROR};
use cam_recorder_config::{DeclaredSession, Settings};
use cam_recorder_events::{FrameIdSource, FrameSource, FrameStatus, ObservationFault};
use cam_recorder_model::CameraName::Camera2;

use crate::{
    recorder::Recorder,
    support::{START, pool},
};

const SESSION: &str = r#"
schema_version = 2
[hardware]
board_serial = "synthetic-board"
frame_rate_hz = 200
pulse_width_us = 20
[camera]
roi = [0, 0, 40, 20]
exposure_time_us = 300
[camera1]
hardware_id = "left"
[camera2]
hardware_id = "right"
[recording]
directory = "/srv/takes"
pre_trigger_frames = 3
post_trigger_frames = 4
"#;

fn request(settings: &Settings) -> OpenRequest {
    let cameras = settings.cameras.iter().map(|(&name, camera)| {
        let requested = RequestedCamera {
            hardware_id: camera.hardware_id.clone(),
            settings: camera.settings.clone(),
        };
        (name, requested)
    });
    OpenRequest {
        hardware: settings.hardware.clone(),
        pixel_format: settings.pixel_format,
        cameras: cameras.collect(),
        front_gpio_board_index: 0,
    }
}

fn buffer_counts(settings: &Settings, opened: &Opened) -> BTreeMap<String, u64> {
    let cameras = settings.cameras.iter();
    cameras
        .map(|(name, camera)| {
            let buffers = opened.cameras[name].driver_buffers;
            (camera.hardware_id.clone(), buffers.into())
        })
        .collect()
}

fn observation(settings: &Settings, fault: CaptureFault) -> ObservationFault {
    let CaptureFault::Image { camera, image } = fault else {
        panic!("not an image: {fault:?}");
    };
    let FailedImage {
        number,
        status,
        error_code,
        error,
    } = image;
    ObservationFault {
        camera_id: settings.cameras[&camera].hardware_id.clone(),
        previous_frame_id: number.map(|number| number - 1),
        frame_id: number,
        source: FrameSource::FramegrabberSdk,
        frame_id_source: FrameIdSource::SdkDmaNumber,
        status: match status {
            ImageStatus::Corrupt => FrameStatus::Corrupt,
            ImageStatus::Incomplete => FrameStatus::Incomplete,
            ImageStatus::FailedBuffer => FrameStatus::FailedBuffer,
        },
        error_code: error_code.map(i64::from),
        error_description: Some(error.to_string()),
    }
}

#[test]
fn the_messages_have_what_the_budget_and_an_event_of_a_fault_need() {
    let declared = DeclaredSession::parse(SESSION.as_bytes()).unwrap();
    let settings = declared.settings();
    let request = request(settings);
    let mut recorder = Recorder::start(Script {
        incidents: vec![Incident::CorruptImage {
            camera: Camera2,
            pulse: 2,
        }],
        ..Script::default()
    });
    let opened = recorder.open(&request);
    let budget = Budget::new(settings, &buffer_counts(settings, &opened)).unwrap();
    assert_eq!(budget.unknown_buffer_counts, [""; 0]);
    let images = u128::from(2 * BUFFERS);
    assert_eq!(budget.acquisition_buffer_bytes, images * 40 * 20);

    let pool = pool(request.slot_layout(&opened.applied).unwrap(), 4);
    recorder.hand_over(&pool);
    recorder.grant(&pool);
    recorder.send(ToCameras::Start(START));
    let fault = loop {
        match recorder.next() {
            FromCameras::Fault(fault) => break fault,
            FromCameras::Group(_) | FromCameras::Started(Ok(_)) => {}
            other => panic!("unexpected {other:?}"),
        }
    };
    let expected = ObservationFault {
        camera_id: "right".to_owned(),
        previous_frame_id: Some(1),
        frame_id: Some(2),
        source: FrameSource::FramegrabberSdk,
        frame_id_source: FrameIdSource::SdkDmaNumber,
        status: FrameStatus::Corrupt,
        error_code: Some(TRANSFER_ERROR.into()),
        error_description: Some("the transfer damaged the image".to_owned()),
    };
    assert_eq!(observation(settings, fault), expected);
}
