//! Reports from a search, a survey or a cleanup.

use std::{io, os::unix::net::UnixStream};

use cam_recorder_camera_protocol::{
    CameraError, Discovery, FromCameras, Inventory, MAX_MESSAGE_BYTES, MessageTooLong, encode,
    send_all,
};

pub fn send(socket: &UnixStream, message: FromCameras) -> io::Result<()> {
    let bytes = bytes(message).map_err(io::Error::other)?;
    send_all(socket, &bytes)
}

fn bytes(message: FromCameras) -> Result<Vec<u8>, MessageTooLong> {
    let FromCameras::Found(mut discovery) = message else {
        return encode(message);
    };
    if let Ok(bytes) = encode(FromCameras::Found(discovery.clone())) {
        return Ok(bytes);
    }

    shorten(&mut discovery);
    let released = discovery.released.clone();
    encode(FromCameras::Found(discovery)).or_else(|error| {
        // Even the successful readings can be too large. Keep the release report.
        encode(FromCameras::Found(Discovery {
            found: Err(CameraError::failed(format_args!(
                "cannot send the camera inventory: {error}"
            ))),
            released,
        }))
    })
}

/// A survey has the same readings as a search. Refuse an inventory that
/// cannot be sent even after shortening long vendor errors.
pub fn survey(inventory: Inventory) -> Result<Inventory, CameraError> {
    if encode(FromCameras::Surveyed(Ok(inventory.clone()))).is_ok() {
        return Ok(inventory);
    }
    let mut discovery = Discovery {
        found: Ok(inventory),
        released: None,
    };
    shorten(&mut discovery);
    encode(FromCameras::Surveyed(discovery.found.clone())).map_err(|error| {
        CameraError::failed(format_args!("cannot send the camera inventory: {error}"))
    })?;
    discovery.found
}

fn shorten(discovery: &mut Discovery) {
    // Keep at least half the message for the readings and their names.
    let errors = errors(discovery);
    let share = MAX_MESSAGE_BYTES / 2 / errors.len().max(1);
    for error in errors {
        let mut text = error.to_string();
        if text.len() > share {
            let end = text.floor_char_boundary(share.saturating_sub("…".len()));
            text.truncate(end);
            text.push('…');
        }
        *error = CameraError::Failed(text);
    }
}

fn errors(discovery: &mut Discovery) -> Vec<&mut CameraError> {
    let mut errors = Vec::new();
    if let Some(report) = &mut discovery.released {
        errors.extend(report.triggers_stopped.as_mut().err());
        errors.extend(report.acknowledgement_low.as_mut().err());
        errors.extend(report.released.as_mut().err());
    }
    let inventory = match &mut discovery.found {
        Ok(inventory) => inventory,
        Err(error) => {
            errors.push(error);
            return errors;
        }
    };
    errors.extend(inventory.front_reference_high.as_mut().err());
    for camera in &mut inventory.cameras {
        errors.extend(camera.link.as_mut().err());
        let state = match &mut camera.state {
            Ok(state) => state,
            Err(error) => {
                errors.push(error);
                continue;
            }
        };
        macro_rules! collect {
            ($source:expr, $($field:ident),+ $(,)?) => {
                $(errors.extend($source.$field.as_mut().err());)+
            };
        }
        collect!(state, transfer_clock_hz, pixel_formats, limits);
        collect!(
            state.settings,
            offset_x,
            offset_y,
            width,
            height,
            pixel_format,
            exposure_time_us,
            gain_db,
            black_level,
            gamma,
            reverse_horizontal,
            reverse_vertical,
            acquisition_frame_rate_enable
        );
        collect!(
            state.ranges,
            offset_x,
            offset_y,
            width,
            height,
            exposure_time_us,
            gain_db,
            black_level,
            gamma,
            frame_rate_hz,
            pulse_width_us
        );
        collect!(
            state.trigger,
            area_trigger_mode,
            link_trigger_source,
            trigger_state,
            pulse_width_us
        );
    }
    errors
}

#[cfg(test)]
mod tests {
    use cam_recorder_camera_protocol::{
        BoardFacts, FoundCamera, Inventory, MessageReader, ReleaseReport,
    };

    use super::*;

    fn search(link: String) -> Discovery {
        let long = CameraError::Failed("bad cable —".repeat(MAX_MESSAGE_BYTES / 10));
        let camera = FoundCamera {
            serial: "synthetic".into(),
            model: "camera".into(),
            connector: 1,
            channel: 0,
            link: Ok(link),
            state: Err(long.clone()),
        };
        let found = Ok(Inventory {
            board: BoardFacts {
                serial: "synthetic".into(),
                model: "board".into(),
                applet: "applet".into(),
                sdk_version: "test".into(),
            },
            connection: None,
            front_reference_high: Err(long.clone()),
            cameras: vec![camera; 4],
        });
        let released = Some(ReleaseReport {
            triggers_stopped: Err(long),
            acknowledgement_low: Ok(()),
            released: Ok(()),
        });
        Discovery { found, released }
    }

    fn received(discovery: Discovery) -> Discovery {
        let encoded = bytes(FromCameras::Found(discovery)).unwrap();
        let answer = MessageReader::new()
            .read::<FromCameras>(&encoded[..])
            .unwrap()
            .unwrap();
        let FromCameras::Found(answer) = answer else {
            panic!("no search answer")
        };
        answer
    }

    #[test]
    fn even_an_oversized_reading_leaves_room_for_the_release_report() {
        let answer = received(search("x".repeat(MAX_MESSAGE_BYTES)));
        let error = answer.found.unwrap_err().to_string();
        assert!(
            error.contains("cannot send the camera inventory"),
            "{error}"
        );
        assert!(!answer.released.unwrap().outputs_are_safe());
    }

    #[test]
    fn search_errors_fit_together_without_losing_the_other_answers() {
        let answer = received(search("link".into()));
        let inventory = answer.found.unwrap();
        assert!(
            inventory
                .front_reference_high
                .unwrap_err()
                .to_string()
                .starts_with("bad cable")
        );
        let cameras = inventory.cameras;
        assert_eq!(cameras.len(), 4);
        for camera in cameras {
            assert_eq!(camera.link.unwrap(), "link");
            assert!(
                camera
                    .state
                    .unwrap_err()
                    .to_string()
                    .starts_with("bad cable")
            );
        }
        let release = answer.released.unwrap();
        assert!(release.triggers_stopped.is_err() && release.released.is_ok());
    }

    #[test]
    fn a_survey_shortens_errors_but_refuses_oversized_readings() {
        let inventory = survey(search("link".into()).found.unwrap()).unwrap();
        assert_eq!(inventory.cameras.len(), 4);
        assert!(encode(FromCameras::Surveyed(Ok(inventory))).is_ok());
        let inventory = search("x".repeat(MAX_MESSAGE_BYTES)).found.unwrap();
        let error = survey(inventory).unwrap_err().to_string();
        assert!(
            error.contains("cannot send the camera inventory"),
            "{error}"
        );
    }

    #[test]
    fn a_failed_send_is_reported() {
        let (socket, other) = UnixStream::pair().unwrap();
        drop(other);
        let message = FromCameras::Found(Discovery {
            found: Err(CameraError::failed("no board")),
            released: None,
        });
        assert!(send(&socket, message).is_err());
    }
}
