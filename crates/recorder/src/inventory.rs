//! Connected frame grabbers and cameras.

use cam_recorder_camera_protocol::{self as protocol, CameraState, Fact};
use cam_recorder_events::{Role, Style, one_line};
use serde::Serialize;
use std::collections::BTreeMap;

/// The keys of the JSON form are a contract with scripts.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Inventory {
    pub boards: Vec<Board>,
    pub cameras: Vec<Camera>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Board {
    pub serial: String,
    /// Identifies the board in [`Camera::board_interface_id`].
    pub interface_id: String,
    pub model: String,
    pub applet: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Camera {
    pub serial: String,
    pub model: String,
    pub friendly_name: String,
    pub board_interface_id: String,
    /// The number of the DMA channel, from 0.
    pub port: String,
    pub gpio_routing: GpioRouting,
    pub frame_trigger_capabilities: FrameTriggerCapabilities,
    /// Height and width.
    pub image_shape: Option<[u32; 2]>,
    pub pixel_format: Option<String>,
    pub exposure_us: Option<f64>,
    pub allocated_buffer_count: Option<u64>,
    /// The number of the connector on the bracket, from 1.
    pub cxp_port: Option<u32>,
    pub device_id: Option<String>,
    pub capabilities: Option<Capabilities>,
}

/// The current route of the Frame Trigger, as far as it is known.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct GpioRouting {
    pub area_trigger_mode: Option<String>,
    pub trigger_input_source: Option<String>,
    pub trigger_input_polarity: Option<String>,
    pub cxp_link_trigger_source: Option<String>,
    pub trigger_state: Option<String>,
    pub pulse_width_us: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct FrameTriggerCapabilities {
    pub internal_generator: bool,
    pub external_input: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Capabilities {
    pub pixel_formats: Vec<String>,
    /// By name, such as `exposure_us`. The maxima of `width` and `height` are
    /// the available image dimensions with the current binning.
    pub numeric: BTreeMap<String, NumericRange>,
    /// The switches that the camera has, such as `reverse_x`.
    pub boolean: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct NumericRange {
    pub minimum: f64,
    pub maximum: f64,
    pub increment: Option<f64>,
}

const UNKNOWN: &str = "unknown";

/// The settings with a range, by their names in the output.
pub(crate) fn ranges(state: &CameraState) -> [(&'static str, &Fact<protocol::SettingRange>); 10] {
    let ranges = &state.ranges;
    [
        ("offset_x", &ranges.offset_x),
        ("offset_y", &ranges.offset_y),
        ("width", &ranges.width),
        ("height", &ranges.height),
        ("exposure_us", &ranges.exposure_time_us),
        ("gain", &ranges.gain_db),
        ("black_level", &ranges.black_level),
        ("gamma", &ranges.gamma),
        ("frame_rate_hz", &ranges.frame_rate_hz),
        ("pulse_width_us", &ranges.pulse_width_us),
    ]
}

/// Whether the channel of a camera has told what its generator can do.
pub(crate) fn has_generator(state: &CameraState) -> bool {
    state.ranges.frame_rate_hz.is_ok() && state.ranges.pulse_width_us.is_ok()
}

pub(crate) fn interface_id(model: &str, serial: &str) -> String {
    format!("{model} SN_{serial}")
}

/// What cannot be read is left out.
impl From<protocol::Inventory> for Inventory {
    fn from(found: protocol::Inventory) -> Self {
        let board = Board {
            interface_id: interface_id(&found.board.model, &found.board.serial),
            serial: found.board.serial,
            model: found.board.model,
            applet: found.board.applet,
        };
        let cameras = found.cameras.into_iter();
        Self {
            cameras: cameras.map(|camera| Camera::new(camera, &board)).collect(),
            boards: vec![board],
        }
    }
}

impl Capabilities {
    fn new(state: &CameraState) -> Self {
        let formats = state.pixel_formats.iter().flatten();
        let known = |(name, range): (&str, &Fact<protocol::SettingRange>)| {
            let range = range.as_ref().ok()?;
            let range = NumericRange {
                minimum: range.lowest,
                maximum: range.highest,
                increment: range.step,
            };
            Some((name.to_owned(), range))
        };
        let settings = &state.settings;
        let switches = [
            ("reverse_x", &settings.reverse_horizontal),
            ("reverse_y", &settings.reverse_vertical),
        ];
        let switches = switches.into_iter().filter(|(_, state)| state.is_ok());
        Self {
            pixel_formats: formats.map(|format| format.name().to_owned()).collect(),
            numeric: ranges(state).into_iter().filter_map(known).collect(),
            boolean: switches.map(|(name, _)| name.to_owned()).collect(),
        }
    }
}

impl Inventory {
    /// Orders the cameras as they are plugged in. Those without a known board
    /// or connector come last.
    pub(crate) fn sort(&mut self) {
        let boards = &self.boards;
        self.cameras.sort_by_cached_key(|camera| {
            let board = position(boards, camera);
            let port = camera.cxp_port;
            let is_unknown = board.is_none() || port.is_none();
            let serial = camera.serial.clone();
            (
                is_unknown,
                board.is_none(),
                board,
                port.is_none(),
                port,
                serial,
            )
        });
    }

    pub(crate) fn text(&self, verbose: bool, identities: bool, style: Style) -> String {
        let mut lines = self.board_lines(verbose, style);
        lines.push(String::new());
        lines.extend(self.camera_lines(verbose, identities, style));
        lines.join("\n") + "\n"
    }

    fn board_lines(&self, verbose: bool, style: Style) -> Vec<String> {
        if self.boards.is_empty() {
            return vec!["No frame grabbers found.".into()];
        }
        let numbers: Vec<_> = (1..=self.boards.len()).map(|n| n.to_string()).collect();
        let mut rows = vec![vec!["Frame grabber", "Serial", "Model", "Applet"]];
        for (number, board) in numbers.iter().zip(&self.boards) {
            rows.push(vec![number, &board.serial, &board.model, &board.applet]);
        }
        if verbose {
            rows[0].push("Interface");
            for (row, board) in rows[1..].iter_mut().zip(&self.boards) {
                row.push(&board.interface_id);
            }
        }
        let mut lines = vec![style.paint(Role::Section, "Detected frame grabbers")];
        lines.extend(table(&rows));
        lines
    }

    fn camera_lines(&self, verbose: bool, identities: bool, style: Style) -> Vec<String> {
        if self.cameras.is_empty() {
            return vec!["No cameras found.".into()];
        }
        let places: Vec<_> = self
            .cameras
            .iter()
            .map(|camera| {
                let port = camera.cxp_port.map(|port| port.to_string());
                let name = match &port {
                    Some(port) => format!("Camera {port}"),
                    None => "Unknown".into(),
                };
                let board = match position(&self.boards, camera) {
                    Some(index) => (index + 1).to_string(),
                    None => known(Some(&camera.board_interface_id), UNKNOWN).into(),
                };
                (name, board, port.unwrap_or_else(|| UNKNOWN.into()))
            })
            .collect();
        let mut rows = vec![vec![
            "Camera",
            "Serial",
            "Model",
            "Frame grabber",
            "CXP port",
        ]];
        for ((name, board, port), camera) in places.iter().zip(&self.cameras) {
            rows.push(vec![name, &camera.serial, &camera.model, board, port]);
        }

        let mut lines = vec![style.paint(Role::Section, "Detected cameras")];
        let mut table = table(&rows).into_iter();
        lines.extend(table.next());
        for (row, camera) in table.zip(&self.cameras) {
            lines.push(row);
            if verbose {
                lines.extend(camera.details());
            }
        }
        if identities {
            return lines;
        }
        lines.push(String::new());
        lines.push("Frame Trigger support in cam-recorder: internal generator only.".into());
        let lacks_generator =
            |camera: &Camera| !camera.frame_trigger_capabilities.internal_generator;
        if self.cameras.iter().any(lacks_generator) {
            let warning = "Some cameras do not report an internal generator. See --verbose.";
            lines.push(style.paint(Role::Warning, warning));
        }
        lines
    }
}

impl Camera {
    fn new(found: protocol::FoundCamera, board: &Board) -> Self {
        let state = found.state.ok();
        let settings = state.as_ref().map(|state| &state.settings);
        let trigger = state.as_ref().map(|state| state.trigger.clone());
        let pixels = |size: &Fact<u64>| u32::try_from(*size.as_ref().ok()?).ok();
        Self {
            friendly_name: format!("{} ({})", found.model, found.serial),
            board_interface_id: board.interface_id.clone(),
            port: found.channel.to_string(),
            gpio_routing: trigger.map_or_else(GpioRouting::default, |trigger| GpioRouting {
                area_trigger_mode: trigger.area_trigger_mode.ok(),
                cxp_link_trigger_source: trigger.link_trigger_source.ok(),
                trigger_state: trigger.trigger_state.ok(),
                pulse_width_us: trigger.pulse_width_us.ok(),
                ..GpioRouting::default()
            }),
            frame_trigger_capabilities: FrameTriggerCapabilities {
                internal_generator: state.as_ref().is_some_and(has_generator),
                external_input: false,
            },
            image_shape: settings.and_then(|now| Some([pixels(&now.height)?, pixels(&now.width)?])),
            pixel_format: settings.and_then(|now| now.pixel_format.clone().ok()),
            exposure_us: settings.and_then(|now| now.exposure_time_us.clone().ok()),
            // Buffers exist only while a session runs, and their number depends on its rate.
            allocated_buffer_count: None,
            cxp_port: Some(found.connector.into()),
            device_id: Some(format!(
                "{}-{}-{}",
                found.serial, board.applet, found.channel
            )),
            capabilities: state.as_ref().map(Capabilities::new),
            serial: found.serial,
            model: found.model,
        }
    }

    fn details(&self) -> Vec<String> {
        let shown = |fact: Option<&str>, otherwise| one_line(known(fact, otherwise)).into_owned();
        let route = &self.gpio_routing;
        let polarity = match &route.trigger_input_polarity {
            Some(polarity) => format!(" ({})", one_line(polarity)),
            None => String::new(),
        };
        let trigger = self.frame_trigger_capabilities;
        let capabilities = match (trigger.internal_generator, trigger.external_input) {
            (true, true) => "internal generator, external input (hardware only)",
            (true, false) => "internal generator",
            (false, true) => "external input (hardware only)",
            (false, false) => "none reported",
        };
        let mut lines = vec![
            format!("    Name: {}", one_line(&self.friendly_name)),
            format!("    Port: {}", shown(Some(&self.port), "unavailable")),
            format!(
                "    Device ID: {}",
                shown(self.device_id.as_deref(), "unavailable")
            ),
            format!("    Hardware Frame Trigger capabilities: {capabilities}"),
            format!(
                "    Current route: {}  /  {}{polarity}  /  {}  /  {}",
                shown(route.area_trigger_mode.as_deref(), UNKNOWN),
                shown(route.trigger_input_source.as_deref(), "unknown input"),
                shown(route.cxp_link_trigger_source.as_deref(), "unknown output"),
                shown(route.trigger_state.as_deref(), "unknown state"),
            ),
        ];
        if let Some(ranges) = self.capabilities.as_ref().map(|caps| &caps.numeric)
            && let (Some(width), Some(height)) = (ranges.get("width"), ranges.get("height"))
        {
            lines.push(format!(
                "    Maximum region: {} × {} pixels with the current binning",
                width.maximum, height.maximum,
            ));
        }
        lines
    }
}

fn position(boards: &[Board], camera: &Camera) -> Option<usize> {
    boards
        .iter()
        .position(|board| board.interface_id == camera.board_interface_id)
}

fn known<'a>(fact: Option<&'a str>, otherwise: &'a str) -> &'a str {
    fact.filter(|fact| !fact.is_empty()).unwrap_or(otherwise)
}

/// Aligns columns. All rows have as many cells as the first one.
fn table(rows: &[Vec<&str>]) -> Vec<String> {
    let rows: Vec<Vec<_>> = rows
        .iter()
        .map(|row| row.iter().map(|cell| one_line(cell)).collect())
        .collect();
    let columns = rows.first().map_or(0, Vec::len);
    let widths: Vec<_> = (0..columns)
        .map(|column| {
            let cells = rows.iter().map(|row| row[column].chars().count());
            cells.max().unwrap_or(0)
        })
        .collect();
    rows.iter()
        .map(|row| {
            let mut line = String::new();
            for (cell, &width) in row.iter().zip(&widths) {
                line += &format!("  {cell:width$}");
            }
            line.trim_end().to_owned()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cameras_without_a_known_place_come_last() {
        let board = |id: &str| Board {
            serial: id.into(),
            interface_id: id.into(),
            model: String::new(),
            applet: String::new(),
        };
        let camera = |serial: &str, board: &str, cxp_port| Camera {
            serial: serial.into(),
            model: String::new(),
            friendly_name: String::new(),
            board_interface_id: board.into(),
            port: String::new(),
            gpio_routing: GpioRouting::default(),
            frame_trigger_capabilities: FrameTriggerCapabilities {
                internal_generator: true,
                external_input: false,
            },
            image_shape: None,
            pixel_format: None,
            exposure_us: None,
            allocated_buffer_count: None,
            cxp_port,
            device_id: None,
            capabilities: None,
        };
        let mut inventory = Inventory {
            boards: vec![board("a"), board("b")],
            cameras: vec![
                camera("no board", "c", Some(1)),
                camera("no port", "a", None),
                camera("b1", "b", Some(1)),
                camera("a2", "a", Some(2)),
                camera("a1", "a", Some(1)),
            ],
        };
        inventory.sort();
        let order: Vec<_> = inventory
            .cameras
            .iter()
            .map(|camera| &camera.serial)
            .collect();
        assert_eq!(order, ["a1", "a2", "b1", "no port", "no board"]);
    }
}
