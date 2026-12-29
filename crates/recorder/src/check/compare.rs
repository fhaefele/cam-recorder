//! Comparing the hardware that a search has found with a session.

use super::{Comparison, HardwareFindings, required::BOARD_INDEX};
use crate::inventory::{has_generator, interface_id, ranges};
use cam_recorder_camera_protocol::{
    BLACK_LEVEL_STEP, BOARD_MODELS, BoardConnection, CAMERA_MODEL, CameraState, EXPOSURE_STEP_US,
    Fact, FoundCamera, Inventory, RATE_MARGIN, SettingRange, TRANSFER_CLOCK_HZ, board_serial,
    camera_link_rate_hz, check_camera_link, check_camera_model, driver_buffers,
};
use cam_recorder_config::{Camera, Hardware, Settings};
use cam_recorder_images::ImageShape;
use cam_recorder_model::{CameraName, PixelFormat};
use cam_recorder_tuning::{AFTER_EXPOSURE_US, estimated_readout_us};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Makes all [required comparisons](super::required_comparisons) that this hardware allows.
/// Unreadable settings fail. An unknown PCIe connection only warns, as at startup.
pub(crate) fn compare(settings: &Settings, found: &Inventory) -> HardwareFindings {
    compare_for_record(settings, found, |_| {})
}

/// When the board is wrong, recording stops before the camera program can warn
/// about slow links at startup. Show those warnings separately from the refusal.
pub(crate) fn compare_for_record(
    settings: &Settings,
    found: &Inventory,
    mut warn: impl FnMut(&str),
) -> HardwareFindings {
    let shape =
        |camera: &Camera| ImageShape::new(camera.settings.readout_region, settings.pixel_format);
    let shapes: Result<Vec<_>, _> = settings.cameras.values().map(shape).collect();
    // Such images are refused by the size of the sensor as well.
    let shapes = shapes.map_err(|error| error.to_string());

    let is_board = found.board.serial == board_serial(&settings.hardware.board_serial);
    let mut comparisons = board(&settings.hardware, found, is_board, &shapes);
    for (&name, camera) in &settings.cameras {
        let mut same = found
            .cameras
            .iter()
            .filter(|other| other.serial == camera.hardware_id);
        let (first, second) = (same.next(), same.next());
        let serials: Vec<_> = first
            .iter()
            .chain(&second)
            .map(|camera| camera.serial.as_str())
            .collect();
        let id = format!("{name}.hardware_id");
        let mut is_found =
            Comparison::new(id, camera.hardware_id.as_str(), serials, second.is_none());
        let Some(first) = first else {
            let connected = found.cameras.iter().map(|camera| camera.serial.as_str());
            let connected: Vec<_> = connected.collect();
            let note = if connected.is_empty() {
                format!("{name} is not connected, and no other camera is")
            } else {
                format!("{name} is not connected, only {}", connected.join(", "))
            };
            comparisons.push(is_found.refused(note));
            continue;
        };
        let one = OneCamera {
            name,
            camera,
            settings,
        };
        if is_found.passed
            && let Some(note) = one.link_warning(first)
        {
            if !is_board {
                warn(&note);
            }
            is_found.note = Some(note);
        }
        comparisons.push(is_found);
        comparisons.extend(one.compare(first, found, is_board));
    }
    if is_board {
        // Discovery accepts just one board, the one at index 0.
        let index = settings.recording.acknowledgement_board_index;
        let board = Comparison::new(BOARD_INDEX, index, 0, true);
        comparisons.push(if index == 0 {
            board
        } else {
            board.refused(
                "there is only one frame grabber. Set recording.acknowledgement_board_index = 0",
            )
        });
    }
    HardwareFindings {
        comparisons,
        buffer_counts: requested_buffers(settings),
    }
}

/// Buffer sizes depend on the requested image and rate. They are checked
/// again against the applied settings before capture.
pub(crate) fn requested_buffers(settings: &Settings) -> BTreeMap<String, u64> {
    settings
        .cameras
        .values()
        .filter_map(|camera| {
            let shape =
                ImageShape::new(camera.settings.readout_region, settings.pixel_format).ok()?;
            let buffers = driver_buffers(shape, settings.hardware.frame_rate_hz);
            Some((camera.hardware_id.clone(), buffers.into()))
        })
        .collect()
}

fn board(
    hardware: &Hardware,
    found: &Inventory,
    is_board: bool,
    shapes: &Result<Vec<ImageShape>, String>,
) -> Vec<Comparison> {
    let (board, configured) = (&found.board, hardware.board_serial.as_str());
    let name = "hardware.board_serial";
    if !is_board {
        let none: [&str; 0] = [];
        let missing = Comparison::new(name, configured, none, false);
        let note = format!(
            "the frame grabber {configured} is not connected, only {}",
            board.serial
        );
        return vec![missing.refused(note)];
    }
    let is_model = BOARD_MODELS.contains(&board.model.as_str());
    let is_applet = board.applet == Hardware::APPLET;
    vec![
        Comparison::new(name, configured, [board.serial.as_str()], true),
        Comparison::new(
            "hardware.applet",
            Hardware::APPLET,
            board.applet.as_str(),
            is_applet,
        ),
        Comparison::new(
            "hardware.model",
            BOARD_MODELS,
            board.model.as_str(),
            is_model,
        ),
        board_rate(hardware.frame_rate_hz, found, shapes),
        reference(&found.front_reference_high),
    ]
}

/// A low input prevents acknowledgement. It says nothing about whether
/// the outputs were safely lowered when the board was released.
fn reference(high: &Fact<bool>) -> Comparison {
    let name = "hardware.front_reference_high";
    match high {
        Ok(true) => Comparison::new(name, true, true, true),
        Ok(false) => Comparison::new(name, true, false, false)
            .refused("Front GPI1 is low. Check the high reference for acknowledgement"),
        Err(error) => Comparison::new(name, true, (), false)
            .refused(format!("Cannot read the Front GPI1 reference. {error}")),
    }
}

/// Whether the board can pass on the images of all cameras.
fn board_rate(
    rate_hz: f64,
    found: &Inventory,
    shapes: &Result<Vec<ImageShape>, String>,
) -> Comparison {
    let name = "hardware.data_rate_hz";
    let shapes = match shapes {
        Ok(shapes) => shapes,
        Err(error) => return Comparison::new(name, rate_hz, (), false).refused(error),
    };
    let Some(connection) = &found.connection else {
        return Comparison {
            note: Some(BoardConnection::UNKNOWN_WARNING.into()),
            ..Comparison::new(name, rate_hz, (), true)
        };
    };
    let rate = Comparison::rate(name, rate_hz, connection.highest_rate_hz(shapes)).estimated();
    match connection.check(shapes, rate_hz) {
        Ok(()) => Comparison {
            note: connection.warning(),
            ..rate
        },
        Err(error) => rate.refused(error),
    }
}

/// A camera of the session.
struct OneCamera<'a> {
    name: CameraName,
    camera: &'a Camera,
    settings: &'a Settings,
}

impl OneCamera<'_> {
    fn compare(&self, found: &FoundCamera, all: &Inventory, is_board: bool) -> Vec<Comparison> {
        let name = |name: &str| format!("{}.{name}", self.name);
        let (board, hardware) = (&all.board, &self.settings.hardware);
        let model = Comparison::new(name("model"), CAMERA_MODEL, found.model.as_str(), true);
        let expected_board = interface_id(&board.model, &board_serial(&hardware.board_serial));
        let state = found.state.as_ref();
        let has_generator = state.is_ok_and(has_generator);
        let mut comparisons = vec![
            match check_camera_model(self.name, &found.model) {
                Ok(()) => model,
                Err(error) => model.refused(error),
            },
            Comparison::new(
                name("board"),
                expected_board,
                interface_id(&board.model, &board.serial),
                is_board,
            ),
            Comparison::new(
                name("internal_generator"),
                true,
                has_generator,
                has_generator,
            ),
            self.buffers(),
        ];
        let capabilities = name("capabilities");
        match state {
            Ok(state) => {
                comparisons.push(Comparison::new(
                    capabilities,
                    "available",
                    "available",
                    true,
                ));
                comparisons.extend(self.capabilities(state));
            }
            Err(error) => comparisons
                .push(Comparison::new(capabilities, "available", (), false).refused(error)),
        }
        comparisons
    }

    fn link_warning(&self, found: &FoundCamera) -> Option<String> {
        let link = found.link.as_ref().ok()?;
        (!link.starts_with("CXP12_")).then(|| {
            format!(
                "{} is connected with {link}, which is not CXP-12. Check its cable and plugs",
                self.name
            )
        })
    }

    fn shape(&self) -> Result<ImageShape, String> {
        let region = self.camera.settings.readout_region;
        ImageShape::new(region, self.settings.pixel_format).map_err(|error| error.to_string())
    }

    /// The camera process takes this many when a session starts.
    fn buffers(&self) -> Comparison {
        let rate_hz = self.settings.hardware.frame_rate_hz;
        let name = format!("{}.allocated_buffer_count", self.name);
        let buffers = Comparison {
            exclusive_minimum: Some(0),
            unit: Some("buffers"),
            ..Comparison::new(name, "> 0", (), false)
        };
        match self.shape() {
            Ok(shape) => {
                let count = driver_buffers(shape, rate_hz);
                Comparison {
                    actual: count.into(),
                    passed: count > 0,
                    ..buffers
                }
            }
            Err(error) => buffers.refused(error),
        }
    }

    fn capabilities(&self, state: &CameraState) -> Vec<Comparison> {
        let name = |name: &str| format!("{}.{name}", self.name);
        let wanted = &self.camera.settings;
        let [x, y, width, height] = wanted.readout_region.to_array();
        let hardware = &self.settings.hardware;
        let format = self.settings.pixel_format;

        let fact = Comparison::new(name("pixel_format"), format.name(), (), false);
        let mut comparisons = vec![match &state.pixel_formats {
            Ok(formats) => Comparison {
                actual: formats.iter().map(|format| format.name()).collect(),
                passed: formats.contains(&format),
                ..fact
            },
            Err(error) => fact.refused(error),
        }];
        for (setting, range) in ranges(state) {
            let check = |value| in_range(name(setting), value, range, None);
            comparisons.push(match setting {
                "offset_x" => check(json!(x)),
                "offset_y" => check(json!(y)),
                "width" => check(json!(width)),
                "height" => check(json!(height)),
                "exposure_us" => in_range(
                    name(setting),
                    json!(wanted.exposure_time_us),
                    range,
                    Some(EXPOSURE_STEP_US),
                ),
                "gain" => check(json!(wanted.gain_db)),
                "black_level" => black_level(name(setting), wanted.black_level, state, format),
                "gamma" => check(json!(wanted.gamma)),
                "frame_rate_hz" => check(json!(hardware.frame_rate_hz)),
                "pulse_width_us" => check_pulse(check(json!(hardware.pulse_width_us)), hardware),
                // Nobody has compared it then, so the session is not ready.
                _ => continue,
            });
        }
        for (setting, current) in [
            ("reverse_x", &state.settings.reverse_horizontal),
            ("reverse_y", &state.settings.reverse_vertical),
        ] {
            let switch = Comparison::new(name(setting), "supported", (), false);
            comparisons.push(match current {
                Ok(_) => Comparison {
                    actual: "supported".into(),
                    passed: true,
                    ..switch
                },
                Err(error) => switch.refused(error),
            });
        }
        for (setting, maximum, end, size) in [
            (
                "roi_x_bounds",
                "WidthMax",
                x.checked_add(width),
                &state.ranges.width,
            ),
            (
                "roi_y_bounds",
                "HeightMax",
                y.checked_add(height),
                &state.ranges.height,
            ),
        ] {
            let bounds = Comparison::new(name(setting), end, (), false);
            comparisons.push(match size {
                Ok(size) => {
                    let limit = size.highest;
                    let mut bounds = Comparison {
                        actual: json!({"maximum": limit}),
                        passed: end.is_some_and(|end| end as f64 <= limit),
                        ..bounds
                    };
                    if let Some(end) = end && !bounds.passed {
                        // This survey runs before setup. A physical sensor
                        // dimension cannot prove a larger region is usable.
                        bounds.note = Some(format!(
                            "{} needs {end} pixels including the offset, but {maximum} is currently {limit}. \
                             Check the region and disable any camera binning before running `check` again",
                            self.name
                        ));
                    }
                    bounds
                }
                Err(error) => bounds.refused(error),
            });
        }
        let clock = name("transfer_clock_hz");
        comparisons.push(match state.transfer_clock_hz {
            Ok(hz) if hz == TRANSFER_CLOCK_HZ => {
                Comparison::new(clock, TRANSFER_CLOCK_HZ, hz, true)
            }
            Ok(hz) => Comparison::new(clock, TRANSFER_CLOCK_HZ, hz, false).refused(format!(
                "{} has a transfer clock of {hz} Hz, expected {TRANSFER_CLOCK_HZ} Hz",
                self.name
            )),
            Err(ref error) => Comparison::new(clock, TRANSFER_CLOCK_HZ, (), false).refused(
                format!("Cannot read the transfer clock for {}. {error}", self.name),
            ),
        });
        comparisons.push(self.rate(state));
        comparisons
    }

    /// Whether the camera can deliver its images at the rate of the session.
    fn rate(&self, state: &CameraState) -> Comparison {
        let rate_hz = self.settings.hardware.frame_rate_hz;
        let name = format!("{}.data_rate_hz", self.name);
        let unknown = |reason: &dyn ToString| {
            Comparison::new(name.as_str(), rate_hz, (), false).refused(reason.to_string())
        };
        let shape = match self.shape() {
            Ok(shape) => shape,
            Err(error) => return unknown(&error),
        };
        let link_hz = camera_link_rate_hz(shape);
        if let Err(error) = check_camera_link(self.name, shape, rate_hz) {
            return Comparison::rate(&name, rate_hz, link_hz)
                .estimated()
                .refused(error);
        }
        let same_image = self.same_image(state);
        let exposure_us = self.camera.settings.exposure_time_us;
        if !same_image || state.settings.exposure_time_us != Ok(exposure_us) {
            let readout = state.limits.as_ref().ok().map(|limits| limits.readout_us);
            let readout = readout.filter(|us| same_image && us.is_finite() && *us > 0.0);
            return self.estimated_rate(&name, shape, readout, link_hz);
        }
        let limits = match &state.limits {
            Ok(limits) => limits,
            Err(error) => return unknown(error),
        };
        let mut reported = Comparison::rate(&name, rate_hz, limits.highest_rate_hz());
        let switch = &state.settings.acquisition_frame_rate_enable;
        let result = limits.check(self.name, rate_hz);
        if let Err(error) = &result
            && limits.check_readings(self.name).is_err()
        {
            return reported.refused(error);
        }
        // Both rates can include the same limit. Only a new measurement
        // can establish the maximum with the switch off.
        if *switch == Ok(true) {
            let note = format!(
                "{} reports at most {} Hz while AcquisitionFrameRateEnable is on. \
                 With the margin this allows {} Hz",
                self.name,
                limits.sensor_hz.min(limits.link_hz),
                reported.actual["maximum"]
            );
            if result.is_err() {
                return reported.refused(format!(
                    "{note}. Disable the limit and run `check` again to verify {rate_hz} Hz"
                ));
            }
            reported.note = Some(format!(
                "{note}. `record` switches it off and checks the rate again during setup"
            ));
        }
        match result {
            Ok(()) => reported,
            Err(error) if switch.is_err() => reported.refused(format!(
                "{error}. Could not read AcquisitionFrameRateEnable. If it is on, \
                 disable it and run `check` again"
            )),
            Err(error) => reported.refused(error),
        }
    }

    /// Readout overlaps exposure, so the longer of readout and exposure
    /// including its pause determines the shortest period.
    ///
    /// Only what was measured can refuse a session. The estimate is right to about a
    /// microsecond, and for a rate at the limit that is not enough.
    fn estimated_rate(
        &self,
        name: &str,
        shape: ImageShape,
        readout_us: Option<f64>,
        link_hz: f64,
    ) -> Comparison {
        let format = self.settings.pixel_format;
        let settings = &self.camera.settings;
        let exposure_us = settings.exposure_time_us + AFTER_EXPOSURE_US;
        let known_us = readout_us.or_else(|| measured_readout_us(shape, format));
        let highest_hz = |shortest_us: f64| link_hz.min(1e6 / shortest_us / (1.0 + RATE_MARGIN));
        // The pause was measured only with this format.
        let certain_us = (format == PixelFormat::Mono8).then_some(exposure_us);
        let certain_us = certain_us
            .unwrap_or_default()
            .max(known_us.unwrap_or_default());
        let certain_hz = highest_hz(certain_us);
        let rate_hz = self.settings.hardware.frame_rate_hz;
        if rate_hz > certain_hz {
            let refused = Comparison::rate(name, rate_hz, certain_hz).estimated();
            return refused.refused(format!(
                "{} cannot deliver {rate_hz} Hz with the estimated timing. Reduce the frame rate, \
                 shorten the exposure or use a smaller readout region",
                self.name
            ));
        }
        let readout_us =
            readout_us.unwrap_or_else(|| estimated_readout_us(settings.readout_region));
        let estimated_hz = highest_hz(readout_us.max(exposure_us).max(certain_us));
        let mut note = format!(
            "{} has other settings now, so `record` checks its exact highest rate when it starts",
            self.name
        );
        if rate_hz > estimated_hz {
            note += &format!(". It is about {estimated_hz:.1} Hz, so it may refuse this session");
        }
        Comparison {
            note: Some(note),
            ..Comparison::rate(name, rate_hz, estimated_hz).estimated()
        }
    }

    fn same_image(&self, state: &CameraState) -> bool {
        let (now, wanted) = (&state.settings, &self.camera.settings);
        let region = [&now.offset_x, &now.offset_y, &now.width, &now.height];
        let wanted_region = wanted.readout_region.to_array();
        let mut region = region.into_iter().zip(wanted_region);
        region.all(|(now, wanted)| *now == Ok(wanted))
            && now.pixel_format.as_deref() == Ok(self.settings.pixel_format.name())
    }
}

/// The shortest readout that is certain from measurements with these cameras. More lines
/// never take less time.
fn measured_readout_us(shape: ImageShape, format: PixelFormat) -> Option<f64> {
    match (format, shape.width(), shape.height()) {
        (PixelFormat::Mono8, 2448, 2048..) => Some(4680.0),
        (PixelFormat::Mono8, 2448, 1024..) => Some(2611.0),
        (PixelFormat::Mono12, 2448, 2048) => Some(6875.0),
        (PixelFormat::Mono12, 2048, 1536) => Some(4550.0),
        _ => None,
    }
}

/// A recording sets the pixel format before the black level. Only these two
/// formats have measured maxima for a change of format.
fn black_level(name: String, level: f64, state: &CameraState, format: PixelFormat) -> Comparison {
    let check = |range| in_range(name, json!(level), range, Some(BLACK_LEVEL_STEP));
    let range = &state.ranges.black_level;
    if state.settings.pixel_format.as_deref() == Ok(format.name()) {
        return check(range);
    }
    let highest = match format {
        PixelFormat::Mono8 => 1023.75,
        PixelFormat::Mono12 => 4095.0,
        PixelFormat::Mono10 => return check(range),
    };
    match range {
        Ok(range) => check(&Ok(SettingRange { highest, ..*range })).estimated(),
        Err(_) => check(range),
    }
}

/// The board counts ticks of 3.2 ns even when it reports no increment.
fn check_pulse(width: Comparison, hardware: &Hardware) -> Comparison {
    const TICK_US: f64 = 0.0032;
    let applied = (hardware.pulse_width_us / TICK_US).round() * TICK_US;
    let period = 1e6 / hardware.frame_rate_hz;
    // The timing checks already explain a pulse that was too long before rounding.
    if !width.passed || hardware.pulse_width_us >= period || applied < period {
        return width;
    }
    width.refused(format!(
        "the frame grabber rounds the pulse to {applied} us, leaving no pause in the \
         {period} us frame period. Reduce hardware.pulse_width_us"
    ))
}

/// `step` is what the camera keeps to if it does not tell it.
fn in_range(
    name: String,
    value: Value,
    range: &Fact<SettingRange>,
    step: Option<f64>,
) -> Comparison {
    let number = value.as_f64();
    let comparison = Comparison::new(name, value, (), false);
    let range = match range {
        Ok(range) => SettingRange {
            step: range.step.or(step),
            ..*range
        },
        Err(error) => return comparison.refused(error),
    };
    Comparison {
        actual: json!({"minimum": range.lowest, "maximum": range.highest, "increment": range.step}),
        passed: number.is_some_and(|number| range.accepts(number)),
        ..comparison
    }
}

impl Comparison {
    /// Of a frame rate with the highest possible one.
    fn rate(name: &str, rate_hz: f64, highest_hz: f64) -> Self {
        // Round down unless that would contradict a successful comparison.
        let rounded = (highest_hz * 100.0).floor() / 100.0;
        let highest_hz = if rounded < rate_hz && rate_hz <= highest_hz {
            rate_hz
        } else {
            rounded
        };
        Self {
            unit: Some("Hz"),
            ..Self::new(name, rate_hz, json!({"maximum": highest_hz}), true)
        }
    }

    fn estimated(self) -> Self {
        Self {
            estimated: true,
            ..self
        }
    }

    fn refused(self, reason: impl ToString) -> Self {
        Self {
            passed: false,
            note: Some(reason.to_string()),
            ..self
        }
    }
}
