use cam_recorder_config::{
    AppliedSession, CameraReadback, Readback, RequestedSession, TunedValues,
};

/// What cameras report that take every value as requested.
pub fn applied(
    session: &RequestedSession,
    change: impl FnOnce(&mut TunedValues),
) -> AppliedSession {
    let mut values = session.tuned_values();
    change(&mut values);
    let requested = session.with_tuned_values(&values).unwrap();
    let settings = requested.settings();
    let readback = Readback {
        frame_rate_hz: settings.hardware.frame_rate_hz,
        pulse_width_us: settings.hardware.pulse_width_us,
        cameras: settings
            .cameras
            .values()
            .map(|camera| {
                let readback = CameraReadback {
                    pixel_format: settings.pixel_format,
                    settings: camera.settings.clone(),
                };
                (camera.hardware_id.clone(), readback)
            })
            .collect(),
    };
    requested.applied(&readback).unwrap()
}
