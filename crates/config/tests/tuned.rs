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
    values.post_trigger_frames = 21.0;
    let right = values.cameras.get_mut(&Camera2).unwrap();
    right.readout_region = [8.0, 4.0, 320.0, 200.0];
    right.exposure_time_us = 2750.5;
    right.black_level = -3.25;
    right.reverse_vertical = true;
    right.orientation_degrees = 270.0;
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
    values.pre_trigger_frames = -1.0;
    values.post_trigger_frames = 0.0;
    let left = values.cameras.get_mut(&Camera1).unwrap();
    left.readout_region = [0.0, 0.0, 640.0, 0.0];
    left.gamma = f64::NAN;
    let right = values.cameras.get_mut(&Camera2).unwrap();
    right.exposure_time_us = -4.0;
    right.gain_db = f64::INFINITY;
    right.orientation_degrees = 45.0;
    assert_eq!(
        fields(&session, &values),
        [
            "hardware.frame_rate_hz",
            "recording.pre_trigger_frames",
            "recording.post_trigger_frames",
            "camera1.roi.height",
            "camera1.gamma",
            "camera2.exposure_time_us",
            "camera2.gain_db",
            "camera2.orientation_degrees",
        ]
    );

    let mut values = session.tuned_values();
    values.post_trigger_frames = 99_961.0;
    assert_eq!(fields(&session, &values), ["recording.window"]);
    let mut values = session.tuned_values();
    values.cameras.remove(&Camera2);
    assert_eq!(fields(&session, &values), ["cameras"]);
}

#[test]
fn a_fraction_is_named_where_an_integer_is_needed() {
    let session = two_cameras();
    let mut values = session.tuned_values();
    values.pre_trigger_frames = 1.5;
    let left = values.cameras.get_mut(&Camera1).unwrap();
    left.orientation_degrees = 45.5;
    let right = values.cameras.get_mut(&Camera2).unwrap();
    right.readout_region[2] = 320.25;
    let errors = session.with_tuned_values(&values).unwrap_err();
    let texts: Vec<String> = errors.iter().map(ToString::to_string).collect();
    assert_eq!(
        texts,
        [
            "recording.pre_trigger_frames must be an integer >= 0 (got 1.5 frames)",
            "camera1.orientation_degrees must be an integer between 0 and 270 in steps of 90 deg \
             (got 45.5 deg)",
            "camera2.roi must be the four integers [OffsetX, OffsetY, Width, Height] in pixels",
        ]
    );
    for unusable in [f64::NAN, f64::INFINITY, 1e300] {
        let mut values = session.tuned_values();
        values.post_trigger_frames = unusable;
        assert_eq!(fields(&session, &values), ["recording.post_trigger_frames"]);
    }
}

#[test]
fn the_same_settings_differ_at_most_in_the_noise_of_the_rate() {
    let session = two_cameras();
    let changed = |change: fn(&mut TunedValues)| {
        let mut values = session.tuned_values();
        change(&mut values);
        session.with_tuned_values(&values).unwrap()
    };
    let slower = changed(|values| values.frame_rate_hz *= 1.0 - 4e-13);
    assert_ne!(slower.canonical_json(), session.canonical_json());
    assert!(session.has_same_settings(&slower) && slower.has_same_settings(&session));
    for other in [
        changed(|values| values.frame_rate_hz *= 1.0 + 1e-6),
        changed(|values| values.cameras.get_mut(&Camera2).unwrap().gain_db += 1e-4),
    ] {
        assert!(!session.has_same_settings(&other));
    }

    // An exposure of 10000 us fits only into the period of the slower rate.
    let with_rate = |rate| {
        let mut values = session.tuned_values();
        values.frame_rate_hz = rate;
        for camera in values.cameras.values_mut() {
            camera.exposure_time_us = 10_000.0;
        }
        session.with_tuned_values(&values).unwrap()
    };
    let (fits, does_not) = (with_rate(99.999_999_95), with_rate(100.0));
    assert!(!fits.has_same_settings(&does_not) && !does_not.has_same_settings(&fits));
    // Both fit, or none does.
    assert!(does_not.has_same_settings(&with_rate(100.000_000_05)));
    // The difference is a tiny bit more than the tolerance for one of these rates.
    let (slow, fast) = (with_rate(43.0), with_rate(43.000_000_043));
    assert!(slow.has_same_settings(&fast) && fast.has_same_settings(&slow));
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
