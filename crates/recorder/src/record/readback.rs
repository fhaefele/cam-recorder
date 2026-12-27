//! Discovery gives the ranges. Only the new opening gives the settings
//! in effect and the speeds for those settings.

use std::collections::BTreeMap;

use cam_recorder_camera_protocol::{
    BLACK_LEVEL_STEP, CameraFacts, EXPOSURE_STEP_US, Fact, Inventory, OpenRefusal, Opened,
    RATE_MARGIN, SettingRange as FoundRange,
};
use cam_recorder_config::{Readback, RequestedSession, Settings};
use cam_recorder_model::CameraName;
use cam_recorder_tuning::{
    CameraRanges, CameraReport, CameraSpeed, Limits, NoReport, SettingRange, Suggestion, Trial,
    TriggerReadback, judge,
};

use super::connected::{Result, hardware};

/// Only a complete, verified opening can supply the first revision.
pub(super) fn verify(
    requested: &RequestedSession,
    inventory: &Inventory,
    opened: &Opened,
) -> Result<()> {
    if opened.board != inventory.board {
        return Err(hardware("the frame grabber changed after discovery"));
    }
    let (generator, limits) = limits(requested.settings(), inventory)?;
    if generator != opened.generator {
        return Err(hardware("the wrong camera generates the Frame Triggers"));
    }
    let observed = trial(&opened.applied, &opened.cameras, opened.board_hz);
    judge(requested, &observed, &limits)
        .map(drop)
        .map_err(hardware)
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
    let observed = trial(&measured.applied, &measured.cameras, measured.board_hz);
    let rejected = judge(requested, &observed, &limits).err()?;
    rejected
        .conflict
        .suggestions
        .into_iter()
        .find_map(|suggestion| match suggestion {
            Suggestion::LowerRate(hz) => Some(hz),
            _ => None,
        })
}

/// The camera name comes from the channel assignment. Its serial comes
/// from the connected camera, never from the session or an earlier search.
fn trial(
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
