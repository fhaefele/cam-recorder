//! What an Apply did to the cameras, and whether the result can be used.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use cam_recorder_config::{AppliedSession, CameraReadback, Readback, RequestedSession};
use cam_recorder_model::CameraName;

use crate::{
    field::{CameraField, Field, changes},
    limits::{CameraRanges, FieldError, Limits, Problem, SettingRange},
    rate::{CameraSpeed, Conflict, check_exposure, check_rate},
};

/// How far the board may be from a requested rate or pulse width, as a share of it.
const BOARD_SHARE: f64 = 0.001;
const PULSE_WIDTH: &str = "hardware.pulse_width_us";
/// The board counts pulse widths in steps of 0.0032 us.
const PULSE_WIDTH_STEP_US: f64 = 0.0032;

/// The step in which the measured cameras round a value, or a little more. It holds
/// for a camera that names no step itself.
///
/// If a camera is further away, it did something else than rounding.
const fn usual_step(field: CameraField) -> f64 {
    match field {
        CameraField::ExposureTime => 1.0,
        // The step is that of the factor, so in dB it depends on the gain.
        CameraField::Gain => 0.001,
        CameraField::BlackLevel => 0.0625,
        CameraField::Gamma => 0.0001,
        // These have to be exact.
        CameraField::ReadoutRegion
        | CameraField::ReverseHorizontal
        | CameraField::ReverseVertical
        | CameraField::Orientation => 0.0,
    }
}

/// What was read back after settings were written to all cameras and to the board.
///
/// It must come from the hardware. A value that was only written does not count. If
/// anything was stopped or written, there is a trial, however it ended.
#[derive(Clone, Debug, PartialEq)]
pub struct Trial {
    pub trigger: Result<TriggerReadback, String>,
    /// The cameras of the session and no others. If one is missing, it is not known what
    /// became of it.
    pub cameras: BTreeMap<CameraName, Result<CameraReport, NoReport>>,
    /// The highest rate at which the frame grabber passes on the images of all cameras,
    /// if it is known.
    pub board_hz: Option<f64>,
}

impl Trial {
    /// Nothing could be read back, for this reason.
    pub fn unknown(reason: impl Into<String>) -> Self {
        Self {
            trigger: Err(reason.into()),
            cameras: BTreeMap::new(),
            board_hz: None,
        }
    }
}

/// Why a camera has no report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoReport {
    /// The attempt ended before anything was written to it.
    NotSet,
    /// Setting it or reading it back failed.
    Failed(String),
}

/// Nothing was stopped or written, and the cameras still run as before. The reason is
/// for example that there is too little memory for the new settings.
///
/// This is no error like others: after the first change of anything only a [`Trial`]
/// says what the cameras have now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotStarted(pub String);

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
    /// The attempt ended before anything was written to it.
    NotSet,
    /// Nothing was reported, so it can have the old or the new settings or a part of them.
    NotKnown,
}

/// Why settings that were tried are not used.
#[derive(Clone, Debug, PartialEq)]
pub struct Rejected {
    pub cameras: BTreeMap<CameraName, CameraOutcome>,
    /// Those of the board or the whole group.
    pub problems: Vec<String>,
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
        problems: Vec::new(),
        conflict: Conflict::default(),
    };
    for name in trial.cameras.keys() {
        if !settings.cameras.contains_key(name) {
            let problem = format!("there is a report of {name}, which the session does not have");
            rejected.problems.push(problem);
        }
    }
    // Only what was compared with the request can become a revision.
    let mut confirmed = BTreeMap::new();
    let mut speeds = BTreeMap::new();
    for (name, camera) in &settings.cameras {
        let outcome = match trial.cameras.get(name) {
            None => CameraOutcome::NotKnown,
            Some(Err(NoReport::NotSet)) => CameraOutcome::NotSet,
            Some(Err(NoReport::Failed(error))) => CameraOutcome::Failed(error.clone()),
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
                    errors if errors.is_empty() => {
                        confirmed.insert(camera.hardware_id.clone(), report.readback.clone());
                        speeds.insert(*name, report.speed);
                        CameraOutcome::Confirmed
                    }
                    errors => CameraOutcome::Differs(errors),
                }
            }
        };
        rejected.cameras.insert(*name, outcome);
    }
    let trigger = match &trial.trigger {
        Ok(trigger) => trigger,
        Err(error) => {
            rejected
                .problems
                .push(format!("the frame trigger: {error}"));
            return Err(rejected);
        }
    };
    let wanted = &settings.hardware;
    for (field, wanted, reported, step) in [
        (
            "hardware.frame_rate_hz",
            wanted.frame_rate_hz,
            trigger.frame_rate_hz,
            0.0,
        ),
        (
            PULSE_WIDTH,
            wanted.pulse_width_us,
            trigger.pulse_width_us,
            PULSE_WIDTH_STEP_US,
        ),
    ] {
        if !is_close(wanted, reported, step.max(wanted.abs() * BOARD_SHARE)) {
            let problem = differs(field, wanted, reported).to_string();
            rejected.problems.push(problem);
        }
    }
    if confirmed.len() != settings.cameras.len() || !rejected.problems.is_empty() {
        return Err(rejected);
    }

    let readback = Readback {
        frame_rate_hz: trigger.frame_rate_hz,
        pulse_width_us: trigger.pulse_width_us,
        cameras: confirmed,
    };
    let applied = match requested.applied(&readback) {
        Ok(applied) => applied,
        Err(error) => {
            rejected.problems.push(error.to_string());
            return Err(rejected);
        }
    };
    // The values that were read back can be a little longer than the requested ones.
    let fits = check_exposure(applied.settings(), limits)
        .and_then(|()| check_rate(applied.settings(), &speeds, trial.board_hz, limits));
    match fits {
        Ok(()) => Ok(applied),
        Err(conflict) => {
            rejected.conflict = conflict.for_request(settings, applied.settings(), limits);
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
    let step =
        |range: fn(&CameraRanges) -> &SettingRange| range(ranges?).step.filter(|step| *step > 0.0);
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
        if !is_close(wanted, reported, step.unwrap_or(usual_step(name))) {
            errors.push(differs(field(name), wanted, reported));
        }
    }
    errors
}

/// Whether `wanted` can have been rounded to `reported`. Without a number it cannot.
fn is_close(wanted: f64, reported: f64, step: f64) -> bool {
    let noise = wanted.abs() * 1e-9;
    (wanted - reported).abs() <= step + noise
}

fn differs(
    field: impl fmt::Display,
    requested: impl ToString,
    reported: impl ToString,
) -> FieldError {
    FieldError::new(
        field,
        Problem::Differs {
            requested: requested.to_string(),
            reported: reported.to_string(),
        },
    )
}

/// The settings that the hardware rounded, with what was requested and what it has.
///
/// The width of the trigger pulse cannot be tuned, so a later revision requests the one
/// that was read back. `pulse_width_us` is what the session was started with.
pub(crate) fn rounded(
    requested: &RequestedSession,
    applied: &AppliedSession,
    pulse_width_us: f64,
) -> Vec<FieldError> {
    let (before, after) = (requested.tables(), applied.tables());
    let tuned = changes(requested, applied).into_iter().map(|field| {
        let (table, key) = field.table_and_key();
        differs(field, &before[table][key], &after[table][key])
    });
    let reported = applied.settings().hardware.pulse_width_us;
    let pulse =
        (reported != pulse_width_us).then(|| differs(PULSE_WIDTH, pulse_width_us, reported));
    tuned.chain(pulse).collect()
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
    /// The recorder began to stop in the middle.
    Cancelled,
}

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut reasons: Vec<String> = Vec::new();
        for (name, outcome) in &self.cameras {
            match outcome {
                CameraOutcome::Confirmed => {}
                CameraOutcome::Differs(errors) => {
                    reasons.extend(errors.iter().map(ToString::to_string))
                }
                CameraOutcome::Failed(error) => reasons.push(format!("{name}: {error}")),
                CameraOutcome::NotSet => reasons.push(format!("{name} was not set")),
                CameraOutcome::NotKnown => {
                    reasons.push(format!("it is not known which settings {name} has"));
                }
            }
        }
        reasons.extend(self.problems.clone());
        reasons.extend(self.conflict.errors.iter().map(ToString::to_string));
        f.write_str(&reasons.join("; "))
    }
}

impl fmt::Display for ApplyResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Running => f.write_str("the settings are being applied"),
            Self::Applied { revision } => write!(f, "applied as revision {revision}"),
            Self::NotStarted(reason) => write!(f, "nothing was changed: {reason}"),
            Self::Rejected(rejected) => rejected.fmt(f),
            Self::NotCommitted(reason) => {
                write!(f, "the settings could not be put into effect: {reason}")
            }
            Self::CamerasLost(reason) => write!(f, "the cameras stopped: {reason}"),
            Self::Cancelled => f.write_str("the recorder began to stop"),
        }
    }
}
