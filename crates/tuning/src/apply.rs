//! What an Apply did to the cameras, and whether the result can be used.

use std::collections::{BTreeMap, BTreeSet};

use cam_recorder_config::{AppliedSession, CameraReadback, Readback, RequestedSession};
use cam_recorder_model::CameraName;

use crate::{
    field::{CameraField, Field},
    limits::{FieldError, Limits, Problem, SettingRange},
    rate::{CameraSpeed, Conflict, check_rate},
};

/// A number may differ by this share if the camera names no step for it.
const TOLERANCE: f64 = 0.001;

/// What was read back after settings were written to all cameras and to the board.
///
/// It must come from the hardware. A value that was only written does not count.
#[derive(Clone, Debug, PartialEq)]
pub struct Trial {
    pub trigger: Result<TriggerReadback, String>,
    /// A camera that was not reached any more is missing.
    pub cameras: BTreeMap<CameraName, Result<CameraReport, String>>,
    /// The highest rate at which the frame grabber passes on the images of all cameras,
    /// if it is known.
    pub board_hz: Option<f64>,
}

/// What the board reports about its frame triggers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TriggerReadback {
    pub frame_rate_hz: f64,
    pub pulse_width_us: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CameraReport {
    /// The serial number that the camera itself reports.
    pub hardware_id: String,
    pub readback: CameraReadback,
    /// For exactly these settings.
    pub speed: CameraSpeed,
}

/// What became of the settings of one camera.
#[derive(Clone, Debug, PartialEq)]
pub enum CameraOutcome {
    /// It confirmed what was requested.
    Confirmed,
    /// It has other settings than requested.
    Differs(Vec<FieldError>),
    /// Setting it or reading it back failed.
    Failed(String),
    /// The attempt ended before its turn.
    NotReached,
}

/// Why settings that were tried are not used.
#[derive(Clone, Debug, PartialEq)]
pub struct Rejected {
    pub cameras: BTreeMap<CameraName, CameraOutcome>,
    /// A problem of the board or the whole group.
    pub problem: Option<String>,
    /// The settings were confirmed, but do not fit together.
    pub conflict: Conflict,
}

/// Decides whether every camera has the requested settings and can deliver them.
pub fn judge(
    requested: &RequestedSession,
    trial: &Trial,
    limits: &Limits,
) -> Result<AppliedSession, Rejected> {
    let settings = requested.settings();
    let mut rejected = Rejected {
        cameras: BTreeMap::new(),
        problem: None,
        conflict: Conflict::default(),
    };
    for (name, camera) in &settings.cameras {
        let outcome = match trial.cameras.get(name) {
            None => CameraOutcome::NotReached,
            Some(Err(error)) => CameraOutcome::Failed(error.clone()),
            Some(Ok(report)) if report.hardware_id != camera.hardware_id => {
                CameraOutcome::Failed(format!(
                    "the settings of camera {} were read back instead of those of {}",
                    report.hardware_id, camera.hardware_id
                ))
            }
            Some(Ok(report)) => {
                let wanted = CameraReadback {
                    pixel_format: settings.pixel_format,
                    settings: camera.settings.clone(),
                };
                match differences(*name, &wanted, &report.readback, limits) {
                    errors if errors.is_empty() => CameraOutcome::Confirmed,
                    errors => CameraOutcome::Differs(errors),
                }
            }
        };
        rejected.cameras.insert(*name, outcome);
    }
    let trigger = match &trial.trigger {
        Ok(trigger) => trigger,
        Err(error) => {
            rejected.problem = Some(format!("the frame trigger: {error}"));
            return Err(rejected);
        }
    };
    let rate = settings.hardware.frame_rate_hz;
    if !is_close(rate, trigger.frame_rate_hz, limits.frame_rate_hz.step) {
        let error = differs(Field::FrameRate, rate, trigger.frame_rate_hz);
        rejected.problem = Some(error.to_string());
    }
    let confirmed = rejected
        .cameras
        .values()
        .all(|outcome| *outcome == CameraOutcome::Confirmed);
    if !confirmed || rejected.problem.is_some() {
        return Err(rejected);
    }

    let reports: BTreeMap<CameraName, &CameraReport> = trial
        .cameras
        .iter()
        .filter_map(|(name, report)| Some((*name, report.as_ref().ok()?)))
        .collect();
    let readback = Readback {
        frame_rate_hz: trigger.frame_rate_hz,
        pulse_width_us: trigger.pulse_width_us,
        cameras: reports
            .values()
            .map(|report| (report.hardware_id.clone(), report.readback.clone()))
            .collect(),
    };
    let applied = match requested.applied(&readback) {
        Ok(applied) => applied,
        Err(error) => {
            rejected.problem = Some(error.to_string());
            return Err(rejected);
        }
    };
    let speeds = reports
        .iter()
        .map(|(name, report)| (*name, report.speed))
        .collect();
    match check_rate(applied.settings(), &speeds, trial.board_hz, limits) {
        Ok(()) => Ok(applied),
        Err(conflict) => {
            rejected.conflict = conflict;
            Err(rejected)
        }
    }
}

fn differences(
    camera: CameraName,
    wanted: &CameraReadback,
    reported: &CameraReadback,
    limits: &Limits,
) -> Vec<FieldError> {
    let mut errors = Vec::new();
    if wanted.pixel_format != reported.pixel_format {
        let formats = (wanted.pixel_format, reported.pixel_format);
        errors.push(differs(Field::PixelFormat, formats.0, formats.1));
    }
    let (wanted, reported) = (&wanted.settings, &reported.settings);
    let field = |field| Field::Camera(camera, field);
    if wanted.readout_region != reported.readout_region {
        let region = |settings: &cam_recorder_config::CameraSettings| {
            format!("{:?}", settings.readout_region.to_array())
        };
        errors.push(differs(
            field(CameraField::ReadoutRegion),
            region(wanted),
            region(reported),
        ));
    }
    for (name, wanted, reported) in [
        (
            CameraField::ReverseHorizontal,
            wanted.reverse_horizontal,
            reported.reverse_horizontal,
        ),
        (
            CameraField::ReverseVertical,
            wanted.reverse_vertical,
            reported.reverse_vertical,
        ),
    ] {
        if wanted != reported {
            errors.push(differs(field(name), wanted, reported));
        }
    }
    let ranges = limits.cameras.get(&camera);
    let step = |range: fn(&crate::CameraRanges) -> &SettingRange| range(ranges?).step;
    for (name, wanted, reported, step) in [
        (
            CameraField::ExposureTime,
            wanted.exposure_time_us,
            reported.exposure_time_us,
            step(|ranges| &ranges.exposure_time_us),
        ),
        (
            CameraField::Gain,
            wanted.gain_db,
            reported.gain_db,
            step(|ranges| &ranges.gain_db),
        ),
        (
            CameraField::BlackLevel,
            wanted.black_level,
            reported.black_level,
            step(|ranges| &ranges.black_level),
        ),
        (
            CameraField::Gamma,
            wanted.gamma,
            reported.gamma,
            step(|ranges| &ranges.gamma),
        ),
    ] {
        if !is_close(wanted, reported, step) {
            errors.push(differs(field(name), wanted, reported));
        }
    }
    errors
}

/// Whether a camera can have rounded `wanted` to `reported`.
fn is_close(wanted: f64, reported: f64, step: Option<f64>) -> bool {
    let allowed = step.unwrap_or(0.0).max(wanted.abs() * TOLERANCE);
    (wanted - reported).abs() <= allowed
}

fn differs(field: Field, requested: impl ToString, reported: impl ToString) -> FieldError {
    FieldError::new(
        field,
        Problem::Differs {
            requested: requested.to_string(),
            reported: reported.to_string(),
        },
    )
}

/// The last Apply, for the operator.
#[derive(Clone, Debug, PartialEq)]
pub struct ApplyReport {
    /// What it was meant to change.
    pub changes: BTreeSet<Field>,
    pub result: ApplyResult,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ApplyResult {
    /// The cameras are still being changed.
    Running,
    /// The settings are in effect as this revision.
    Applied { revision: u32 },
    /// Nothing was changed, because of this problem.
    NotStarted(String),
    /// The cameras did not take the settings or cannot deliver them.
    Rejected(Rejected),
    /// The cameras took the settings, but they could not be put into effect.
    NotCommitted(String),
    /// The cameras stopped in the middle.
    CamerasLost(String),
}
