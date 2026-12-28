//! Discovery gives the ranges. Only the new opening gives the settings
//! in effect and the speeds for those settings.

use std::collections::BTreeMap;

use cam_recorder_camera_protocol::{
    BLACK_LEVEL_STEP, CameraFacts, EXPOSURE_STEP_US, Fact, Inventory, OpenRefusal, Opened,
    RATE_MARGIN, RejectedSettings, SettingRange as FoundRange,
};
use cam_recorder_config::{Readback, RequestedSession, Settings};
use cam_recorder_model::CameraName;
use cam_recorder_tuning::{
    CameraRanges, CameraReport, CameraSpeed, Limits, NoReport, SettingRange, Suggestion, Trial,
    TriggerReadback, judge,
};

use super::connected::{Result, hardware};

/// Keep the limits from discovery together with the trial that passed
/// them. A refused opening never supplies this evidence.
pub(super) struct Verified {
    pub opened: Opened,
    pub limits: Limits,
    pub trial: Trial,
}

pub(super) fn verify(
    requested: &RequestedSession,
    inventory: &Inventory,
    opened: Opened,
) -> Result<Verified> {
    if opened.board != inventory.board {
        return Err(hardware("the frame grabber changed after discovery"));
    }
    let (generator, limits) = limits(requested.settings(), inventory)?;
    if generator != opened.generator {
        return Err(hardware("the wrong camera generates the Frame Triggers"));
    }
    let verified = Verified {
        trial: trial(&opened.applied, &opened.cameras, opened.board_hz),
        limits,
        opened,
    };
    judge(requested, &verified.trial, &verified.limits).map_err(hardware)?;
    Ok(verified)
}

/// Keep the driver error even if the generator rounded the rate down enough
/// for the measured limits to pass. Such an opening was still refused.
pub(super) fn lower_rate(
    requested: &RequestedSession,
    inventory: &Inventory,
    refusal: &OpenRefusal,
) -> Option<f64> {
    let measured = refusal.readback.as_ref()?;
    let (_, limits) = limits(requested.settings(), inventory).ok()?;
    suggested_rate(requested, measured, &limits)
}

fn suggested_rate(
    requested: &RequestedSession,
    measured: &RejectedSettings,
    limits: &Limits,
) -> Option<f64> {
    let observed = trial(&measured.applied, &measured.cameras, measured.board_hz);
    let rejected = judge(requested, &observed, limits).err()?;
    rejected
        .conflict
        .suggestions
        .into_iter()
        .find_map(|suggestion| match suggestion {
            Suggestion::LowerRate(hz) => Some(hz),
            _ => None,
        })
        .filter(|&hz| {
            // An exposure conflict can suggest a rate before any speeds
            // are compared. Check the entire group and reject unusable
            // readout times just as the driver would on the next opening.
            measured
                .board_hz
                .is_none_or(|board| board.is_finite() && hz <= board)
                && measured.cameras.iter().all(|(&name, facts)| {
                    measured
                        .applied
                        .cameras
                        .get(&facts.serial)
                        .is_some_and(|camera| {
                            facts
                                .limits(camera.settings.exposure_time_us)
                                .check(name, hz)
                                .is_ok()
                        })
                })
        })
}

/// The camera name comes from the channel assignment. Its serial comes
/// from the connected camera, never from the session or an earlier search.
pub(super) fn trial(
    applied: &Readback,
    cameras: &BTreeMap<CameraName, CameraFacts>,
    board_hz: Option<f64>,
) -> Trial {
    let report = |facts: &CameraFacts| {
        let readback = applied
            .cameras
            .get(&facts.serial)
            .ok_or_else(|| NoReport::Failed("the camera did not report its settings".into()))?;
        Ok(CameraReport {
            hardware_id: facts.serial.clone(),
            readback: readback.clone(),
            speed: CameraSpeed {
                sensor_hz: facts.highest_acquisition_rate_hz,
                link_hz: facts.highest_transfer_rate_hz,
                readout_us: facts.sensor_readout_us,
            },
        })
    };
    Trial {
        trigger: Ok(TriggerReadback {
            frame_rate_hz: applied.frame_rate_hz,
            pulse_width_us: applied.pulse_width_us,
        }),
        cameras: cameras
            .iter()
            .map(|(&name, facts)| (name, report(facts)))
            .collect(),
        board_hz,
    }
}

/// The recorder already compared each requested camera with exactly one
/// discovered serial. Map capabilities by that same identifier, even when
/// the cameras were found in another order.
fn limits(settings: &Settings, inventory: &Inventory) -> Result<(CameraName, Limits)> {
    let (&generator, _) = settings
        .cameras
        .iter()
        .min_by_key(|(_, camera)| &camera.hardware_id)
        .ok_or_else(|| hardware("no camera was requested"))?;
    let mut cameras = BTreeMap::new();
    let mut frame_rate_hz = None;
    for (&name, request) in &settings.cameras {
        let found = inventory
            .cameras
            .iter()
            .find(|found| found.serial == request.hardware_id)
            .ok_or_else(|| hardware(format!("{name} was not found")))?;
        let state = found.state.as_ref().map_err(hardware)?;
        let ranges = &state.ranges;
        if name == generator {
            frame_rate_hz = Some(range(&ranges.frame_rate_hz, None)?);
        }
        cameras.insert(
            name,
            CameraRanges {
                pixel_formats: state.pixel_formats.as_ref().map_err(hardware)?.clone(),
                offset_x: range(&ranges.offset_x, None)?,
                offset_y: range(&ranges.offset_y, None)?,
                width: range(&ranges.width, None)?,
                height: range(&ranges.height, None)?,
                exposure_time_us: range(&ranges.exposure_time_us, Some(EXPOSURE_STEP_US))?,
                gain_db: range(&ranges.gain_db, None)?,
                black_level: range(&ranges.black_level, Some(BLACK_LEVEL_STEP))?,
                gamma: range(&ranges.gamma, None)?,
            },
        );
    }
    let limits = Limits {
        frame_rate_hz: frame_rate_hz.ok_or_else(|| hardware("no generator was found"))?,
        rate_margin: RATE_MARGIN,
        cameras,
    };
    Ok((generator, limits))
}

fn range(found: &Fact<FoundRange>, measured_step: Option<f64>) -> Result<SettingRange> {
    let range = found.as_ref().map_err(hardware)?;
    Ok(SettingRange {
        lowest: range.lowest,
        highest: range.highest,
        step: range.step.or(measured_step),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cam_recorder_config::{CameraReadback, DeclaredSession};
    use cam_recorder_model::CameraName::{Camera1, Camera2};
    use std::path::Path;

    fn refused(exposure_us: u32) -> (RequestedSession, RejectedSettings, Limits) {
        let session = format!(
            r#"schema_version = 2
[hardware]
board_serial = "synthetic"
frame_rate_hz = 200
pulse_width_us = 12
[camera]
roi = [0, 0, 80, 60]
exposure_time_us = 1000
[camera1]
hardware_id = "left"
exposure_time_us = {exposure_us}
[camera2]
hardware_id = "right"
[recording]
directory = "recordings"
pre_trigger_frames = 10
post_trigger_frames = 20
"#
        );
        let requested = DeclaredSession::parse(session.as_bytes())
            .unwrap()
            .with_directory(Path::new("/recordings"))
            .unwrap();
        let settings = requested.settings();
        let applied = Readback {
            frame_rate_hz: 200.0,
            pulse_width_us: 12.0,
            cameras: settings
                .cameras
                .values()
                .map(|camera| {
                    (
                        camera.hardware_id.clone(),
                        CameraReadback {
                            pixel_format: settings.pixel_format,
                            settings: camera.settings.clone(),
                        },
                    )
                })
                .collect(),
        };
        let camera = |serial: &str, channel| CameraFacts {
            serial: serial.to_owned(),
            model: "synthetic".into(),
            connector: channel + 1,
            channel,
            driver_buffers: 8,
            sensor_readout_us: 300.0,
            highest_acquisition_rate_hz: 250.0,
            highest_transfer_rate_hz: 225.0,
            link: Ok("simulated".into()),
        };
        let measured = RejectedSettings {
            applied,
            cameras: [(Camera1, camera("left", 0)), (Camera2, camera("right", 1))].into(),
            board_hz: Some(300.0),
        };
        let limits = Limits {
            cameras: BTreeMap::new(),
            frame_rate_hz: SettingRange {
                lowest: 1.0,
                highest: 1000.0,
                step: None,
            },
            rate_margin: RATE_MARGIN,
        };
        (requested, measured, limits)
    }

    #[test]
    fn no_rate_can_fix_an_unusable_readout() {
        let (requested, mut measured, limits) = refused(1000);
        measured
            .cameras
            .get_mut(&Camera1)
            .unwrap()
            .highest_acquisition_rate_hz = 100.0;
        assert_eq!(suggested_rate(&requested, &measured, &limits), Some(99.5));
        measured
            .cameras
            .get_mut(&Camera1)
            .unwrap()
            .sensor_readout_us = 0.0;
        assert_eq!(suggested_rate(&requested, &measured, &limits), None);
    }

    #[test]
    fn a_rate_for_a_long_exposure_must_also_fit_the_other_camera_and_board() {
        // With the margin, 200 Hz leaves only 4975 us for the exposure.
        let (requested, mut measured, limits) = refused(4980);
        let hz = suggested_rate(&requested, &measured, &limits).unwrap();
        assert!((180.0..200.0).contains(&hz));
        measured.board_hz = Some(120.0);
        assert_eq!(suggested_rate(&requested, &measured, &limits), None);
        measured.board_hz = None;
        measured
            .cameras
            .get_mut(&Camera2)
            .unwrap()
            .highest_transfer_rate_hz = 100.0;
        assert_eq!(suggested_rate(&requested, &measured, &limits), None);
    }
}
