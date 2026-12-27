//! Settings that change while a session runs.

use std::path::Path;

use cam_recorder_config::{DeclaredSession, RequestedSession, TunedValues};
use cam_recorder_model::{CameraName::*, PixelFormat, ReadoutRegion};

fn session(text: &str) -> RequestedSession {
    let declared = DeclaredSession::parse(text.as_bytes()).unwrap();
    let directory = declared.directory().to_owned();
    declared.with_directory(&directory).unwrap()
}

fn two_cameras() -> RequestedSession {
    session(include_str!("data/two-cameras.toml"))
}

fn fields(session: &RequestedSession, values: &TunedValues) -> Vec<String> {
    let errors = session.with_tuned_values(values).unwrap_err();
    errors
        .iter()
        .map(|error| error.field().to_owned())
        .collect()
}

#[test]
fn unchanged_values_give_the_same_session() {
    for text in [
        include_str!("data/two-cameras.toml"),
        include_str!("data/every-key.toml"),
    ] {
        let session = session(text);
        let same = session.with_tuned_values(&session.tuned_values()).unwrap();
        assert_eq!(same, session);
    }
}

#[test]
fn changed_values_leave_everything_else_as_it_was() {
    let before = two_cameras();
    let mut values = before.tuned_values();
    values.pixel_format = PixelFormat::Mono12;
    values.frame_rate_hz = 62.5;
    values.post_trigger_frames = 21;
    let right = values.cameras.get_mut(&Camera2).unwrap();
    right.readout_region = [8, 4, 320, 200];
    right.exposure_time_us = 2750.5;
    right.black_level = -3.25;
    right.reverse_vertical = true;
    right.orientation_degrees = 270;
    let after = before.with_tuned_values(&values).unwrap();

    assert_eq!(after.tuned_values(), values);
    assert_ne!(after.sha256(), before.sha256());
    assert_eq!(after.directory(), before.directory());
    let camera = &after.settings().cameras[&Camera2];
    assert_eq!(camera.hardware_id, "cam-right");
    assert_eq!(
        Ok(camera.settings.readout_region),
        ReadoutRegion::new(8, 4, 320, 200)
    );
    assert_eq!(
        after.settings().cameras[&Camera1],
        before.settings().cameras[&Camera1]
    );
    assert_eq!(after.settings().preview, before.settings().preview);
}

#[test]
fn every_wrong_value_is_named_with_its_camera() {
    let session = two_cameras();
    let mut values = session.tuned_values();
    values.frame_rate_hz = 0.0;
    values.pre_trigger_frames = -1;
    let left = values.cameras.get_mut(&Camera1).unwrap();
    left.readout_region = [0, 0, 640, 0];
    left.gamma = f64::NAN;
    let right = values.cameras.get_mut(&Camera2).unwrap();
    right.exposure_time_us = -4.0;
    right.gain_db = f64::INFINITY;
    right.orientation_degrees = 45;
    assert_eq!(
        fields(&session, &values),
        [
            "hardware.frame_rate_hz",
            "recording.pre_trigger_frames",
            "camera1.roi.height",
            "camera1.gamma",
            "camera2.exposure_time_us",
            "camera2.gain_db",
            "camera2.orientation_degrees",
        ]
    );

    let mut values = session.tuned_values();
    values.post_trigger_frames = 99_961;
    assert_eq!(fields(&session, &values), ["recording.window"]);
    let mut values = session.tuned_values();
    values.cameras.remove(&Camera2);
    assert_eq!(fields(&session, &values), ["cameras"]);
}

#[test]
fn the_tables_hold_every_value_and_the_compact_ones_the_majority() {
    let session = session(include_str!("data/every-key.toml"));
    let tables = session.tables();
    let compact = session.compact_tables();
    assert_eq!(tables["recording"], compact["recording"]);
    assert_eq!(
        Path::new(tables["recording"]["directory"].trim_matches('"')),
        session.directory()
    );
    // Two of three cameras share the region.
    assert_eq!(tables["camera1"]["roi"], "[64,8,1280,720]");
    assert_eq!(compact["camera"]["roi"], "[64,8,1280,720]");
    assert!(!compact["camera1"].contains_key("roi"));
    assert_eq!(compact["camera3"]["roi"], "[0,256,1280,512]");
    assert_eq!(compact["camera"]["gamma"], "0.45");
    assert_eq!(compact["camera4"]["gamma"], "1e+16");
    assert!(!tables["camera"].contains_key("gamma"));
}
