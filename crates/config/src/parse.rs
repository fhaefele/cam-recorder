//! The tables, keys, defaults and limits of session files with schema 2.

use std::collections::BTreeMap;

use cam_recorder_model::{CameraName, Orientation, PixelFormat, ReadoutRegion, SegmentWindow};
use toml::de::DeTable;

use crate::{
    MAX_DOCUMENT_BYTES,
    error::{Bounds, ConfigError},
    filename::FilenameTemplate,
    number::{Actual, Decimal, Number},
    quantity,
    settings::{
        Camera, CameraSettings, GpioEdge, Hardware, KeyboardBinding, Preview, Recording, Settings,
    },
    table::{Entry, FloatLimits, FloatRange, IntegerLimits, Table, beyond_64_bits},
};

pub(crate) const SCHEMA_VERSION: i64 = 2;

const CAMERA_KEYS: &[&str] = &[
    "roi",
    "pixel_format",
    "exposure_time_us",
    "gain_db",
    "black_level",
    "gamma",
    "reverse_horizontal",
    "reverse_vertical",
    "orientation_degrees",
];

pub(crate) const FRAME_RATE: FloatLimits = limits(FloatRange::Positive, "Hz");
pub(crate) const PULSE_WIDTH: FloatLimits = limits(FloatRange::Positive, "us");
pub(crate) const EXPOSURE: FloatLimits = limits(FloatRange::Positive, "us");
pub(crate) const GAIN: FloatLimits = limits(FloatRange::NotNegative, "dB");
pub(crate) const BLACK_LEVEL: FloatLimits = limits(FloatRange::Any, "level");
pub(crate) const GAMMA: FloatLimits = limits(FloatRange::Positive, "ratio");
pub(crate) const ORIENTATION: IntegerLimits = IntegerLimits::between(0, 270, "deg").in_steps_of(90);

const fn limits(range: FloatRange, unit: &'static str) -> FloatLimits {
    FloatLimits { range, unit }
}

/// The settings and the recording directory as written.
pub(crate) fn document(content: &[u8]) -> Result<(Settings, String), ConfigError> {
    check_size(content.len())?;
    let text = std::str::from_utf8(content).map_err(|error| {
        document_error(format!("not UTF-8 text at byte {}", error.valid_up_to()))
    })?;
    if text.starts_with('\u{feff}') {
        return Err(document_error(
            "line 1, column 1: a byte order mark is not allowed".to_owned(),
        ));
    }
    let entries = DeTable::parse(text).map_err(|error| {
        let start = error.span().map_or(0, |span| span.start);
        let before = text.get(..start).unwrap_or(text);
        let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
        document_error(format!(
            "line {}, column {}: {}",
            before.matches('\n').count() + 1,
            before[line_start..].chars().count() + 1,
            error.message()
        ))
    })?;
    session(Table::document(entries.get_ref()))
}

pub(crate) fn check_size(bytes: usize) -> Result<(), ConfigError> {
    if bytes <= MAX_DOCUMENT_BYTES {
        return Ok(());
    }
    Err(too_many_bytes("configuration", "the session file", bytes))
}

pub(crate) fn too_many_bytes(field: &str, what: &str, bytes: usize) -> ConfigError {
    let bounds = Bounds {
        maximum: Some(MAX_DOCUMENT_BYTES as i64),
        ..Bounds::default()
    };
    ConfigError::with_message(
        field,
        format!("{what} exceeds the limit of {MAX_DOCUMENT_BYTES} bytes"),
    )
    .measured(Actual::Integer(bytes.to_string()), "bytes", bounds)
}

fn document_error(message: String) -> ConfigError {
    ConfigError::with_message("configuration", message)
}

fn session(document: Table<'_>) -> Result<(Settings, String), ConfigError> {
    let version = document.entry("schema_version");
    let number = version.number(&[])?;
    if number.and_then(|number| number.to_i64()) != Some(SCHEMA_VERSION) {
        return Err(version.refuse(&format!("must be the integer {SCHEMA_VERSION}")));
    }
    let mut tables = vec![
        "schema_version",
        "hardware",
        "camera",
        "recording",
        "preview",
    ];
    tables.extend(CameraName::ALL.map(CameraName::as_str));
    document.refuse_unknown_keys(&tables)?;

    let (hardware, exact_frame_rate) = hardware(document.required_table("hardware")?)?;
    let (pixel_format, cameras) = cameras(document)?;
    let (recording, directory) =
        recording(document.required_table("recording")?, &exact_frame_rate)?;
    let preview = preview(document)?;
    let settings = Settings {
        hardware,
        pixel_format,
        cameras,
        recording,
        preview,
    };
    Ok((settings, directory))
}

fn hardware(table: Table<'_>) -> Result<(Hardware, Decimal), ConfigError> {
    table.refuse_unknown_keys(&[
        "board_serial",
        "applet",
        "frame_trigger_source",
        "frame_rate_hz",
        "pulse_width_us",
        "frame_trigger_output_enabled",
    ])?;
    let only = |key: &str, supported: &str| {
        let entry = table.entry(key);
        if entry.text(Some(supported))? == supported {
            Ok(())
        } else {
            Err(entry.refuse(&format!("must be {supported:?}, nothing else is supported")))
        }
    };
    only("frame_trigger_source", Hardware::FRAME_TRIGGER_SOURCE)?;
    only("applet", Hardware::APPLET)?;

    let frame_rate = table.entry("frame_rate_hz");
    let exact = frame_rate
        .number(quantity::RATE)?
        .unwrap_or(Number::Unusable);
    let frame_rate_hz = checked_frame_rate("hardware.frame_rate_hz", &exact)?;
    let exact = exact
        .to_decimal()
        .ok_or_else(|| frame_rate.refuse("must be a number"))?;

    let pulse_width = table
        .entry("pulse_width_us")
        .number(quantity::MICROSECONDS)?
        .unwrap_or(Number::Unusable);
    let hardware = Hardware {
        board_serial: table.entry("board_serial").text(None)?,
        frame_rate_hz,
        pulse_width_us: PULSE_WIDTH.check("hardware.pulse_width_us", &pulse_width)?,
        frame_trigger_output_enabled: table.entry("frame_trigger_output_enabled").flag(false)?,
    };
    Ok((hardware, exact))
}

/// The frame rate as a float, if the frame period is one too.
pub(crate) fn checked_frame_rate(path: &str, number: &Number) -> Result<f64, ConfigError> {
    let rate = FRAME_RATE.check(path, number)?;
    if (1e9 / rate).is_finite() {
        Ok(rate)
    } else {
        Err(
            ConfigError::new(path, "is too low to represent the frame period").measured(
                Actual::from(number),
                "Hz",
                Bounds::default(),
            ),
        )
    }
}

fn cameras(
    document: Table<'_>,
) -> Result<(PixelFormat, BTreeMap<CameraName, Camera>), ConfigError> {
    let defaults = document.table("camera")?;
    defaults.refuse_unknown_keys(CAMERA_KEYS)?;
    let format = defaults.entry("pixel_format");
    let pixel_format = format
        .text(Some(PixelFormat::Mono8.name()))?
        .parse()
        .map_err(|_| format.refuse("must be Mono8, Mono10 or Mono12"))?;

    let mut cameras: BTreeMap<CameraName, Camera> = BTreeMap::new();
    for name in CameraName::ALL {
        let table = document.table(name.as_str())?;
        if !table.is_present() {
            continue;
        }
        let camera = camera(table, defaults)?;
        let twin = cameras
            .iter()
            .find(|(_, other)| other.hardware_id == camera.hardware_id);
        if let Some((twin, _)) = twin {
            return Err(table
                .entry("hardware_id")
                .refuse(&format!("must differ from {twin}.hardware_id")));
        }
        cameras.insert(name, camera);
    }
    if cameras.is_empty() {
        let bounds = Bounds {
            minimum: Some(1),
            maximum: Some(CameraName::ALL.len() as i64),
            ..Bounds::default()
        };
        return Err(ConfigError::with_message(
            "camera_count",
            "a session needs one to four of the tables camera1 to camera4".to_owned(),
        )
        .measured(
            Actual::Integer(cameras.len().to_string()),
            "cameras",
            bounds,
        ));
    }
    Ok((pixel_format, cameras))
}

fn camera(table: Table<'_>, defaults: Table<'_>) -> Result<Camera, ConfigError> {
    if table.contains("pixel_format") {
        return Err(table
            .entry("pixel_format")
            .refuse("is not supported, set the common format in [camera]"));
    }
    let supported: Vec<&str> = [CAMERA_KEYS, &["hardware_id"]].concat();
    table.refuse_unknown_keys(&supported)?;

    // The whole value of a key comes from one of the two tables.
    let entry = |key: &str| table.entry(key).or(defaults.entry(key));
    let degrees = entry("orientation_degrees");
    let orientation = degrees.integer(quantity::DEGREES, ORIENTATION, 0)?;
    Ok(Camera {
        orientation: Orientation::try_from(orientation)
            .map_err(|error| degrees.refuse(&error.to_string()))?,
        settings: CameraSettings {
            readout_region: readout_region(&entry("roi"))?,
            exposure_time_us: entry("exposure_time_us").float(
                quantity::MICROSECONDS,
                EXPOSURE,
                1000.0,
            )?,
            gain_db: entry("gain_db").float(quantity::DECIBEL, GAIN, 0.0)?,
            black_level: entry("black_level").float(&[], BLACK_LEVEL, 0.0)?,
            gamma: entry("gamma").float(&[], GAMMA, 1.0)?,
            reverse_horizontal: entry("reverse_horizontal").flag(false)?,
            reverse_vertical: entry("reverse_vertical").flag(false)?,
        },
        hardware_id: table.entry("hardware_id").text(None)?,
    })
}

fn readout_region(entry: &Entry<'_>) -> Result<ReadoutRegion, ConfigError> {
    checked_region(entry.path(), &entry.array().unwrap_or_default())
}

/// The region that x, y, width and height describe.
pub(crate) fn checked_region(path: &str, values: &[Number]) -> Result<ReadoutRegion, ConfigError> {
    if values.len() != 4
        || values
            .iter()
            .any(|value| !matches!(value, Number::Integer(_)))
    {
        return Err(ConfigError::new(
            path,
            "must be the four integers [OffsetX, OffsetY, Width, Height] in pixels",
        ));
    }
    let mut region = [0; 4];
    for ((component, name), value) in region
        .iter_mut()
        .zip(["x", "y", "width", "height"])
        .zip(values)
    {
        let is_size = matches!(name, "width" | "height");
        if value.is_negative() || (is_size && value.is_below_one()) {
            let (problem, bounds) = if is_size {
                (
                    "must be positive",
                    Bounds {
                        exclusive_minimum: Some(0),
                        ..Bounds::default()
                    },
                )
            } else {
                (
                    "must not be negative",
                    Bounds {
                        minimum: Some(0),
                        ..Bounds::default()
                    },
                )
            };
            let path = format!("{path}.{name}");
            return Err(ConfigError::new(path, problem).measured(
                Actual::from(value),
                "px",
                bounds,
            ));
        }
        *component = value
            .to_i64()
            .ok_or_else(|| beyond_64_bits(path, value, "px"))?
            .unsigned_abs();
    }
    let [x, y, width, height] = region;
    ReadoutRegion::new(x, y, width, height).map_err(|error| ConfigError::new(path, error))
}

fn recording(table: Table<'_>, frame_rate: &Decimal) -> Result<(Recording, String), ConfigError> {
    if table.contains("boost_mode") {
        return Err(table.entry("boost_mode").refuse(
            "was renamed to recording.recording_capacity. Use only recording_capacity in [recording]",
        ));
    }
    table.refuse_unknown_keys(&[
        "directory",
        "filename",
        "pre_trigger_frames",
        "post_trigger_frames",
        "boundary_timeout_ms",
        "recording_capacity",
        "writer_workers",
        "gzip_compression_level",
        "auto_recovery",
        "keyboard_enabled",
        "keyboard_binding",
        "front_gpio_enabled",
        "front_gpio_active_edge",
        "front_gpio_debounce_ms",
        "acknowledgement_board_index",
        "acknowledgement_pulse_ms",
    ])?;

    let binding = table.entry("keyboard_binding");
    let keyboard_binding = KeyboardBinding::parse(&binding.text(Some("Ctrl+R"))?)
        .ok_or_else(|| binding.refuse("must be Ctrl+LETTER, excluding Ctrl+C"))?;
    let edge = table.entry("front_gpio_active_edge");
    let front_gpio_active_edge = match edge.text(Some(GpioEdge::Rising.name()))?.as_str() {
        "rising" => GpioEdge::Rising,
        "falling" => GpioEdge::Falling,
        _ => return Err(edge.refuse("must be rising or falling")),
    };
    let recording_capacity = table.entry("recording_capacity").integer(
        &[],
        IntegerLimits::at_least(1, "segments"),
        1,
    )?;
    let workers = table.entry("writer_workers");
    let writer_workers = workers.integer(&[], IntegerLimits::at_least(1, "workers"), 1)?;
    if writer_workers > recording_capacity {
        let bounds = Bounds {
            maximum: Some(recording_capacity),
            ..Bounds::default()
        };
        return Err(workers
            .refuse(&format!(
                "cannot exceed recording.recording_capacity ({recording_capacity})"
            ))
            .measured(
                Actual::Integer(writer_workers.to_string()),
                "workers",
                bounds,
            ));
    }
    let milliseconds = |key: &str, range, default| {
        table
            .entry(key)
            .float(quantity::MILLISECONDS, limits(range, "ms"), default)
    };
    let recording = Recording {
        acknowledgement_pulse_ms: acknowledgement_pulse(&table.entry("acknowledgement_pulse_ms"))?,
        window: window(table, frame_rate)?,
        boundary_timeout_ms: milliseconds("boundary_timeout_ms", FloatRange::Positive, 1000.0)?,
        recording_capacity: recording_capacity.unsigned_abs(),
        writer_workers: writer_workers.unsigned_abs(),
        keyboard_enabled: table.entry("keyboard_enabled").flag(true)?,
        keyboard_binding,
        front_gpio_enabled: table.entry("front_gpio_enabled").flag(false)?,
        front_gpio_active_edge,
        front_gpio_debounce_ms: milliseconds(
            "front_gpio_debounce_ms",
            FloatRange::NotNegative,
            1.0,
        )?,
        acknowledgement_board_index: table
            .entry("acknowledgement_board_index")
            .integer(&[], IntegerLimits::at_least(0, "index"), 0)?
            .unsigned_abs(),
        auto_recovery: table.entry("auto_recovery").flag(true)?,
        gzip_compression_level: small(
            &table.entry("gzip_compression_level"),
            &[],
            (0, 9, "level"),
            1,
        )?,
        filename: FilenameTemplate::parse(
            &table
                .entry("filename")
                .text(Some(FilenameTemplate::DEFAULT))?,
        )?,
    };
    Ok((recording, directory(&table.entry("directory"))?))
}

fn acknowledgement_pulse(entry: &Entry<'_>) -> Result<f64, ConfigError> {
    let Some(number) = entry.number(quantity::MILLISECONDS)? else {
        return Ok(1.0);
    };
    let pulse = limits(FloatRange::Any, "ms").check(entry.path(), &number)?;
    if number.is_below_one() {
        let bounds = Bounds {
            minimum: Some(1),
            ..Bounds::default()
        };
        return Err(entry.refuse("must be at least 1 ms").measured(
            Actual::from(&number),
            "ms",
            bounds,
        ));
    }
    // Durations travel to the camera process as a u64 count of nanoseconds. The
    // nearest float cannot distinguish the last such count from the first overflow.
    let nanos_per_ms = Decimal::new(1_u8.into(), 6);
    let millis = number.to_decimal().expect("a finite number");
    if millis.times(&nanos_per_ms).rounded_half_up() > u64::MAX.into() {
        return Err(entry
            .refuse("is too long to send to the camera process")
            .measured(Actual::from(&number), "ms", Bounds::default()));
    }
    Ok(pulse)
}

fn window(table: Table<'_>, frame_rate: &Decimal) -> Result<SegmentWindow, ConfigError> {
    let pre = table.entry("pre_trigger_frames").frames(frame_rate, 0)?;
    let post = table.entry("post_trigger_frames").frames(frame_rate, 1)?;
    checked_window(pre, post)
}

/// The window of two numbers of frames that are allowed on their own.
pub(crate) fn checked_window(pre: i64, post: i64) -> Result<SegmentWindow, ConfigError> {
    let window = match (u32::try_from(pre), u32::try_from(post)) {
        (Ok(pre), Ok(post)) => SegmentWindow::new(pre, post).ok(),
        _ => None,
    };
    window.ok_or_else(|| {
        let total = i128::from(pre) + i128::from(post);
        let maximum = SegmentWindow::MAX_FRAMES;
        let bounds = Bounds {
            maximum: Some(i64::from(maximum)),
            ..Bounds::default()
        };
        ConfigError::with_message(
            "recording.window",
            format!(
                "recording.pre_trigger_frames and recording.post_trigger_frames \
                 together exceed {maximum} frames"
            ),
        )
        .measured(Actual::Integer(total.to_string()), quantity::FRAMES, bounds)
    })
}

fn directory(entry: &Entry<'_>) -> Result<String, ConfigError> {
    let directory = entry.text(None)?;
    if directory.contains('\0') {
        return Err(entry.refuse("must not contain a NUL character"));
    }
    if directory.starts_with('~') {
        return Err(entry.refuse(
            "must not start with ~, which is not expanded to a home directory. \
             Write the full path",
        ));
    }
    Ok(directory)
}

fn preview(document: Table<'_>) -> Result<Preview, ConfigError> {
    let table = document.table("preview")?;
    table.refuse_unknown_keys(&[
        "enabled",
        "port",
        "max_width",
        "max_height",
        "frame_rate_hz",
        "worker_cpu_percent",
        "worker_memory_mib",
    ])?;
    let entry = |key| table.entry(key);
    Ok(Preview {
        port: small(&entry("port"), &[], (0, 65535, "port"), 8765)?,
        max_width: small(&entry("max_width"), quantity::PIXELS, (1, 1920, "px"), 640)?,
        max_height: small(&entry("max_height"), quantity::PIXELS, (1, 1080, "px"), 480)?,
        frame_rate_hz: small(&entry("frame_rate_hz"), quantity::RATE, (1, 30, "Hz"), 30)?,
        worker_cpu_percent: small(
            &entry("worker_cpu_percent"),
            quantity::PERCENT,
            (10, 200, "%"),
            100,
        )?,
        worker_memory_mib: small(
            &entry("worker_memory_mib"),
            quantity::MEBIBYTES,
            (256, 1024, "MiB"),
            512,
        )?,
        enabled: entry("enabled").flag(true)?,
    })
}

/// An integer whose limits fit the type that holds it.
fn small<T: TryFrom<i64>>(
    entry: &Entry<'_>,
    units: &[quantity::Unit],
    (minimum, maximum, unit): (i64, i64, &'static str),
    default: i64,
) -> Result<T, ConfigError> {
    let value = entry.integer(
        units,
        IntegerLimits::between(minimum, maximum, unit),
        default,
    )?;
    T::try_from(value).map_err(|_| entry.refuse("is out of range"))
}
