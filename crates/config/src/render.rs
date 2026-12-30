//! The canonical JSON and the effective TOML of a session.

use std::collections::BTreeMap;

use cam_recorder_model::PixelFormat;

use crate::{
    float_text, json,
    parse::SCHEMA_VERSION,
    settings::{Camera, Hardware, Preview, Recording, Settings},
};

/// The values of a session as TOML text, by table and key.
pub type Tables = BTreeMap<&'static str, BTreeMap<&'static str, String>>;

/// Keys and their values as JSON text.
///
/// Except for a DEL character in a string, the JSON text of a string, number,
/// boolean or integer array is also the TOML text of the same value.
type Section = BTreeMap<&'static str, String>;

const CAMERA_DEFAULTS: &str = "camera";

/// Compact JSON with all defaults filled in and all keys sorted.
///
/// Recordings store its SHA-256. The same resolved settings must always
/// yield identical bytes, even if a default changes.
pub(crate) fn canonical_json(settings: &Settings, directory: &str) -> String {
    let sections: Vec<(&str, String)> = sections(settings, directory)
        .iter()
        .map(|(name, section)| {
            let entries = section.iter().map(|(key, value)| (*key, value.as_str()));
            (*name, json::object(entries))
        })
        .collect();
    let version = SCHEMA_VERSION.to_string();
    // "schema_version" sorts after the name of every table.
    json::object(
        sections
            .iter()
            .map(|(name, section)| (*name, section.as_str()))
            .chain([("schema_version", version.as_str())]),
    )
}

/// A short TOML document that reads back as the same session.
pub(crate) fn effective_toml(settings: &Settings, directory: &str) -> String {
    let mut text = format!("schema_version = {SCHEMA_VERSION}\n");
    for (name, table) in compact_tables(settings, directory) {
        text += &format!("\n[{name}]\n");
        for (key, value) in table {
            text += &format!("{key} = {value}\n");
        }
    }
    text
}

pub(crate) fn tables(settings: &Settings, directory: &str) -> Tables {
    let mut tables = sections(settings, directory);
    for value in tables.values_mut().flat_map(BTreeMap::values_mut) {
        *value = value.replace('\u{7f}', "\\u007F");
    }
    tables
}

/// The tables with each value that more than half of the cameras share moved to
/// `[camera]`.
pub(crate) fn compact_tables(settings: &Settings, directory: &str) -> Tables {
    let mut tables = tables(settings, directory);
    move_common_values(&mut tables, settings);
    tables
}

fn move_common_values(sections: &mut BTreeMap<&'static str, Section>, settings: &Settings) {
    let names: Vec<&str> = settings.cameras.keys().map(|name| name.as_str()).collect();
    let Some(keys) = names.first().and_then(|name| sections.get(name)) else {
        return;
    };
    let keys: Vec<&str> = keys
        .keys()
        .copied()
        .filter(|key| *key != "hardware_id")
        .collect();
    for key in keys {
        let values: Vec<String> = names
            .iter()
            .filter_map(|name| sections.get(name)?.get(key).cloned())
            .collect();
        let common = values
            .iter()
            .find(|value| 2 * values.iter().filter(|other| other == value).count() > names.len());
        let Some(common) = common else {
            continue;
        };
        for name in &names {
            if let Some(section) = sections.get_mut(name) {
                section.retain(|other, value| *other != key || value != common);
            }
        }
        sections
            .entry(CAMERA_DEFAULTS)
            .or_default()
            .insert(key, common.clone());
    }
}

fn sections(settings: &Settings, directory: &str) -> BTreeMap<&'static str, Section> {
    let Settings {
        hardware,
        pixel_format,
        cameras,
        recording,
        preview,
    } = settings;
    let mut sections = BTreeMap::from([
        ("hardware", hardware_section(hardware)),
        (CAMERA_DEFAULTS, defaults_section(*pixel_format)),
        ("recording", recording_section(recording, directory)),
        ("preview", preview_section(preview)),
    ]);
    for (name, camera) in cameras {
        sections.insert(name.as_str(), camera_section(camera));
    }
    sections
}

fn hardware_section(hardware: &Hardware) -> Section {
    let Hardware {
        board_serial,
        frame_rate_hz,
        pulse_width_us,
        frame_trigger_output_enabled,
    } = hardware;
    Section::from([
        ("board_serial", json::string(board_serial)),
        ("applet", json::string(Hardware::APPLET)),
        (
            "frame_trigger_source",
            json::string(Hardware::FRAME_TRIGGER_SOURCE),
        ),
        ("frame_rate_hz", float_text::shortest(*frame_rate_hz)),
        ("pulse_width_us", float_text::shortest(*pulse_width_us)),
        (
            "frame_trigger_output_enabled",
            frame_trigger_output_enabled.to_string(),
        ),
    ])
}

fn defaults_section(pixel_format: PixelFormat) -> Section {
    Section::from([("pixel_format", json::string(pixel_format.name()))])
}

fn camera_section(camera: &Camera) -> Section {
    let Camera {
        hardware_id,
        orientation,
        settings,
    } = camera;
    let [x, y, width, height] = settings.readout_region.to_array();
    Section::from([
        ("hardware_id", json::string(hardware_id)),
        ("orientation_degrees", orientation.degrees().to_string()),
        ("roi", format!("[{x},{y},{width},{height}]")),
        (
            "exposure_time_us",
            float_text::shortest(settings.exposure_time_us),
        ),
        ("gain_db", float_text::shortest(settings.gain_db)),
        ("black_level", float_text::shortest(settings.black_level)),
        ("gamma", float_text::shortest(settings.gamma)),
        (
            "reverse_horizontal",
            settings.reverse_horizontal.to_string(),
        ),
        ("reverse_vertical", settings.reverse_vertical.to_string()),
    ])
}

fn recording_section(recording: &Recording, directory: &str) -> Section {
    let Recording {
        filename,
        window,
        boundary_timeout_ms,
        recording_capacity,
        writer_workers,
        gzip_compression_level,
        auto_recovery,
        keyboard_enabled,
        keyboard_binding,
        front_gpio_enabled,
        front_gpio_active_edge,
        front_gpio_debounce_ms,
        acknowledgement_board_index,
        acknowledgement_pulse_ms,
    } = recording;
    Section::from([
        ("directory", json::string(directory)),
        ("filename", json::string(filename.as_str())),
        (
            "pre_trigger_frames",
            window.pre_trigger_frames().to_string(),
        ),
        (
            "post_trigger_frames",
            window.post_trigger_frames().to_string(),
        ),
        (
            "boundary_timeout_ms",
            float_text::shortest(*boundary_timeout_ms),
        ),
        ("recording_capacity", recording_capacity.to_string()),
        ("writer_workers", writer_workers.to_string()),
        ("gzip_compression_level", gzip_compression_level.to_string()),
        ("auto_recovery", auto_recovery.to_string()),
        ("keyboard_enabled", keyboard_enabled.to_string()),
        ("keyboard_binding", json::string(keyboard_binding.as_str())),
        ("front_gpio_enabled", front_gpio_enabled.to_string()),
        (
            "front_gpio_active_edge",
            json::string(front_gpio_active_edge.name()),
        ),
        (
            "front_gpio_debounce_ms",
            float_text::shortest(*front_gpio_debounce_ms),
        ),
        (
            "acknowledgement_board_index",
            acknowledgement_board_index.to_string(),
        ),
        (
            "acknowledgement_pulse_ms",
            float_text::shortest(*acknowledgement_pulse_ms),
        ),
    ])
}

fn preview_section(preview: &Preview) -> Section {
    let Preview {
        enabled,
        port,
        max_width,
        max_height,
        frame_rate_hz,
        worker_cpu_percent,
        worker_memory_mib,
    } = preview;
    Section::from([
        ("enabled", enabled.to_string()),
        ("port", port.to_string()),
        ("max_width", max_width.to_string()),
        ("max_height", max_height.to_string()),
        ("frame_rate_hz", frame_rate_hz.to_string()),
        ("worker_cpu_percent", worker_cpu_percent.to_string()),
        ("worker_memory_mib", worker_memory_mib.to_string()),
    ])
}
