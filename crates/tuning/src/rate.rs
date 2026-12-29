//! Whether exposure, readout and the connections leave enough time for the frame rate.

use std::collections::BTreeMap;

use cam_recorder_config::{Settings, TunedValues};
use cam_recorder_model::{CameraName, ReadoutRegion};

use crate::{
    field::{CameraField, Field},
    limits::{FieldError, Limits, Problem},
    region::smaller_region,
};

/// The pause measured between the end of one Mono8 exposure and the next.
pub const AFTER_EXPOSURE_US: f64 = 263.0;
/// The fixed part of the measured readout takes as long as this many rows.
const EXTRA_ROWS: f64 = 268.0;
/// Allow twelve more rows when suggesting a crop. This reduces the target
/// height before rounding down to the camera step.
const CROP_EXTRA_ROWS: f64 = EXTRA_ROWS + 12.0;
/// Two periods with a smaller difference are the same one, calculated in two ways.
const PERIOD_NOISE_US: f64 = 0.01;

/// Estimate readout time from the measured time per row and fixed overhead.
/// Use the camera's own reading when available.
pub fn estimated_readout_us(region: ReadoutRegion) -> f64 {
    const ROW_US: f64 = 2.0205;
    (region.height() as f64 + EXTRA_ROWS) * ROW_US
}

/// What a camera reports for exactly the settings that it has.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraSpeed {
    /// The highest rate that exposure and readout allow.
    pub sensor_hz: f64,
    /// The highest rate that its connection to the board allows.
    pub link_hz: f64,
    pub readout_us: f64,
}

impl CameraSpeed {
    fn shortest_period_us(&self) -> Option<f64> {
        let rate = self.sensor_hz.min(self.link_hz);
        let known = [self.sensor_hz, self.link_hz]
            .iter()
            .all(|rate| rate.is_finite() && *rate > 0.0);
        known.then(|| 1e6 / rate)
    }
}

/// Why settings do not fit together, and what would help.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Conflict {
    pub errors: Vec<FieldError>,
    /// The highest rate for all other settings, if it is known.
    pub highest_rate_hz: Option<f64>,
    /// Each should resolve the known limits on its own. Applying it can reveal
    /// another limit, such as a slow connection hidden by a long exposure.
    pub suggestions: Vec<Suggestion>,
}

impl Conflict {
    /// Changes suggestions for the settings that were read back into those for the
    /// requested ones.
    ///
    /// The hardware will round a new value like the old one. If it made one larger, a
    /// value just below that could be higher than what the operator asked for.
    pub(crate) fn for_request(
        mut self,
        requested: &Settings,
        reported: &Settings,
        limits: &Limits,
    ) -> Self {
        let wanted_hz = requested.hardware.frame_rate_hz;
        let share = wanted_hz / reported.hardware.frame_rate_hz;
        let adapt = |suggestion| match suggestion {
            Suggestion::LowerRate(rate) if share < 1.0 => {
                lower_rate(rate * share, wanted_hz, limits)
            }
            Suggestion::LowerRate(rate) if rate >= wanted_hz => None,
            Suggestion::ShorterExposure(exposures) => {
                let shorter = exposures.into_iter().map(|(name, exposure_us)| {
                    let exposure_of = |settings: &Settings| {
                        Some(settings.cameras.get(&name)?.settings.exposure_time_us)
                    };
                    let longer_us = exposure_of(reported)? - exposure_of(requested)?;
                    if longer_us <= 0.0 {
                        return Some((name, exposure_us));
                    }
                    let range = &limits.cameras.get(&name)?.exposure_time_us;
                    Some((name, range.at_most(exposure_us - longer_us, 1.0)?))
                });
                let shorter: Option<BTreeMap<_, _>> = shorter.collect();
                shorter.map(Suggestion::ShorterExposure)
            }
            other => Some(other),
        };
        self.suggestions = self.suggestions.into_iter().filter_map(adapt).collect();
        self
    }
}

/// Other values for a draft. Only an Apply shows whether the cameras accept them.
#[derive(Clone, Debug, PartialEq)]
pub enum Suggestion {
    LowerRate(f64),
    ShorterExposure(BTreeMap<CameraName, f64>),
    /// Estimated from the time that the current region takes.
    SmallerRegion(BTreeMap<CameraName, ReadoutRegion>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SuggestionKind {
    LowerRate,
    ShorterExposure,
    SmallerRegion,
}

impl Suggestion {
    pub const fn kind(&self) -> SuggestionKind {
        match self {
            Self::LowerRate(_) => SuggestionKind::LowerRate,
            Self::ShorterExposure(_) => SuggestionKind::ShorterExposure,
            Self::SmallerRegion(_) => SuggestionKind::SmallerRegion,
        }
    }

    pub(crate) fn put_into(&self, values: &mut TunedValues) {
        match self {
            Self::LowerRate(rate) => values.frame_rate_hz = *rate,
            Self::ShorterExposure(exposures) => {
                for (name, exposure) in exposures {
                    if let Some(camera) = values.cameras.get_mut(name) {
                        camera.exposure_time_us = *exposure;
                    }
                }
            }
            Self::SmallerRegion(regions) => {
                for (name, region) in regions {
                    if let Some(camera) = values.cameras.get_mut(name) {
                        camera.readout_region = region.to_array().map(|pixels| pixels as f64);
                    }
                }
            }
        }
    }
}

/// Refuses exposures and trigger pulses that cannot fit into a frame period, whatever the
/// camera is.
///
/// This needs no camera, so it comes before an Apply stops anything. Afterwards
/// [`check_rate`] decides with what the cameras report. The suggestions leave as much
/// time after the exposure as the measured cameras need, which is no reason to refuse
/// anything here. The trigger pulse is no part of a draft, so only a lower rate helps
/// if it is too long.
pub fn check_exposure(settings: &Settings, limits: &Limits) -> Result<(), Conflict> {
    let share = 1.0 + limits.rate_margin;
    let longest_us = 1e6 / settings.hardware.frame_rate_hz / share;
    let mut conflict = Conflict::default();
    let mut longest_exposure_us = 0.0_f64;
    let mut shorter = Some(BTreeMap::new());
    for (name, camera) in &settings.cameras {
        let exposure_us = camera.settings.exposure_time_us;
        longest_exposure_us = longest_exposure_us.max(exposure_us);
        if exposure_us <= longest_us {
            continue;
        }
        let possible = limits.cameras.get(name).and_then(|ranges| {
            ranges
                .exposure_time_us
                .at_most(longest_us - AFTER_EXPOSURE_US, 1.0)
        });
        collect(&mut shorter, *name, possible);
        let problem = Problem::ExposureTooLong {
            exposure_us,
            longest_us,
        };
        let field = Field::Camera(*name, CameraField::ExposureTime);
        conflict.errors.push(FieldError::new(field, problem));
    }
    // What is left is the trigger pulse. The rate is the setting that can change for it.
    let named = |field: &str| conflict.errors.iter().any(|error| error.field == field);
    let pulse: Vec<FieldError> = settings
        .timing_errors()
        .into_iter()
        .filter(|error| !named(error.field()))
        .map(|error| FieldError::new(Field::FrameRate, Problem::Rule(error)))
        .collect();
    if !pulse.is_empty() {
        shorter = None;
        conflict.errors.extend(pulse);
    }
    if conflict.errors.is_empty() {
        return Ok(());
    }
    let shortest_us = settings
        .hardware
        .pulse_width_us
        .max(longest_exposure_us + AFTER_EXPOSURE_US);
    let rate = settings.hardware.frame_rate_hz;
    let lower = lower_rate(1e6 / shortest_us / share, rate, limits);
    conflict.suggestions.extend(lower);
    let shorter = shorter.map(Suggestion::ShorterExposure);
    conflict.suggestions.extend(shorter);
    Err(conflict)
}

/// Refuses settings that a camera, its connection or the frame grabber cannot deliver.
///
/// `settings` are those that were read back, `speeds` what each camera reports for
/// them, and `board_hz` is the highest rate at which the frame grabber passes on such
/// images of all cameras, if it is known. NaN is no known rate.
pub fn check_rate(
    settings: &Settings,
    speeds: &BTreeMap<CameraName, CameraSpeed>,
    board_hz: Option<f64>,
    limits: &Limits,
) -> Result<(), Conflict> {
    let rate = settings.hardware.frame_rate_hz;
    let share = 1.0 + limits.rate_margin;
    let period_us = 1e6 / rate / share;
    let mut errors = Vec::new();
    let mut highest_rate_hz = f64::INFINITY;
    let mut all_known = true;
    let mut shorter = Some(BTreeMap::new());
    let mut smaller = Some(BTreeMap::new());

    for (name, camera) in &settings.cameras {
        let speed = speeds.get(name);
        let shortest_us = speed.and_then(CameraSpeed::shortest_period_us);
        let (Some(speed), Some(shortest_us)) = (speed, shortest_us) else {
            all_known = false;
            errors.push(FieldError::new(name, Problem::UnknownRate));
            continue;
        };
        let highest = 1e6 / shortest_us / share;
        highest_rate_hz = highest_rate_hz.min(highest);
        if rate <= highest {
            continue;
        }
        errors.push(FieldError::new(
            Field::FrameRate,
            Problem::CameraTooSlow {
                camera: *name,
                highest_rate_hz: highest,
            },
        ));
        let ranges = limits.cameras.get(name);
        let exposure_us = camera.settings.exposure_time_us;
        // Different rates reveal a separate transfer limit, even when the
        // sensor is slower still. With equal rates the camera can be counting
        // the exposure in both. Only another Apply can then reveal a slow link.
        let transfer_too_slow = speed.link_hz < speed.sensor_hz
            || (speed.link_hz > speed.sensor_hz && rate > speed.link_hz / share);
        let region_is_the_reason = transfer_too_slow
            || period_us < speed.readout_us
            || exposure_us + AFTER_EXPOSURE_US + PERIOD_NOISE_US < shortest_us;
        let exposure = (!region_is_the_reason)
            .then_some(ranges)
            .flatten()
            // The shortest period follows a long exposure one to one.
            .and_then(|ranges| {
                let longest_us = exposure_us - (shortest_us - period_us);
                ranges.exposure_time_us.at_most(longest_us, 1.0)
            });
        collect(&mut shorter, *name, exposure);
        let region = (region_is_the_reason && exposure_us + AFTER_EXPOSURE_US <= period_us)
            .then_some(ranges)
            .flatten()
            .and_then(|ranges| {
                let region = camera.settings.readout_region;
                let rows = (region.height() as f64 + CROP_EXTRA_ROWS) * period_us / shortest_us;
                smaller_region(region, rows - CROP_EXTRA_ROWS, ranges)
            });
        collect(&mut smaller, *name, region);
    }
    let mut only_rate_helps = false;
    if let Some(board_hz) = board_hz.filter(|rate| !rate.is_nan()) {
        highest_rate_hz = highest_rate_hz.min(board_hz);
        if rate > board_hz {
            only_rate_helps = true;
            let problem = Problem::BoardTooSlow {
                highest_rate_hz: board_hz,
            };
            errors.push(FieldError::new(Field::FrameRate, problem));
        }
    }
    if errors.is_empty() {
        return Ok(());
    }
    let mut conflict = Conflict {
        errors,
        ..Conflict::default()
    };
    if all_known {
        conflict.highest_rate_hz = Some(highest_rate_hz);
        conflict
            .suggestions
            .extend(lower_rate(highest_rate_hz, rate, limits));
        if !only_rate_helps {
            let shorter = shorter.map(Suggestion::ShorterExposure);
            let smaller = smaller.map(Suggestion::SmallerRegion);
            conflict
                .suggestions
                .extend(shorter.into_iter().chain(smaller));
        }
    }
    Err(conflict)
}

/// Adds a value for one camera. Without one, the whole suggestion is no help.
fn collect<T>(all: &mut Option<BTreeMap<CameraName, T>>, name: CameraName, value: Option<T>) {
    match value {
        Some(value) => {
            if let Some(all) = all {
                all.insert(name, value);
            }
        }
        None => *all = None,
    }
}

/// A rate that is possible and lower than `now_hz`.
fn lower_rate(highest_hz: f64, now_hz: f64, limits: &Limits) -> Option<Suggestion> {
    let rate = limits.frame_rate_hz.at_most(highest_hz, 0.01)?;
    (rate > 0.0 && rate < now_hz).then_some(Suggestion::LowerRate(rate))
}
