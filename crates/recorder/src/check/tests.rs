//! Comparisons with a search result, without the board or a camera process.

use super::{Comparison, compare};
use cam_recorder_camera_protocol::{
    BOARD_MODELS, BoardConnection, BoardFacts, CAMERA_MODEL, CameraError, CameraLimits,
    CameraState, CurrentSettings, FoundCamera, Inventory, PciLink, SettingRange, SettingRanges,
    TRANSFER_CLOCK_HZ, TriggerRouting,
};
use cam_recorder_config::{DeclaredSession, Hardware, Settings};
use cam_recorder_model::PixelFormat;

fn session() -> Settings {
    DeclaredSession::parse(b"schema_version = 2\n\
        [hardware]\nboard_serial = \"board-7\"\nframe_rate_hz = 200\npulse_width_us = 12\n\
        [camera]\nroi = [0, 0, 2448, 2048]\nexposure_time_us = 1000\n\
        [camera1]\nhardware_id = \"left\"\n[camera2]\nhardware_id = \"right\"\n\
        [recording]\ndirectory = \"recordings\"\npre_trigger_frames = 10\npost_trigger_frames = 20\n")
        .unwrap().settings().clone()
}

fn inventory() -> Inventory {
    let range = |highest| {
        Ok(SettingRange {
            lowest: 0.0,
            highest,
            step: None,
            tolerance: 0.001,
        })
    };
    let link = PciLink {
        gigatransfers_per_s: 8.0,
        lanes: 8,
    };
    let camera = |serial: &str, channel| FoundCamera {
        serial: serial.into(),
        model: CAMERA_MODEL.into(),
        connector: channel + 1,
        channel,
        link: Ok("CXP12_X1".into()),
        state: Ok(CameraState {
            transfer_clock_hz: Ok(TRANSFER_CLOCK_HZ),
            settings: CurrentSettings {
                offset_x: Ok(0),
                offset_y: Ok(0),
                width: Ok(2448),
                height: Ok(2048),
                exposure_time_us: Ok(1000.0),
                pixel_format: Ok("Mono8".into()),
                gain_db: Ok(0.0),
                black_level: Ok(0.0),
                gamma: Ok(1.0),
                reverse_horizontal: Ok(false),
                reverse_vertical: Ok(false),
                acquisition_frame_rate_enable: Ok(false),
            },
            pixel_formats: Ok(PixelFormat::ALL.into()),
            limits: Ok(CameraLimits {
                sensor_hz: 213.675,
                link_hz: 213.675,
                exposure_us: 1000.0,
                readout_us: 4680.0,
            }),
            ranges: SettingRanges {
                offset_x: range(2447.0),
                offset_y: range(2047.0),
                width: range(2448.0),
                height: range(2048.0),
                exposure_time_us: range(1e6),
                gain_db: range(24.0),
                black_level: range(1023.75),
                gamma: range(2.0),
                frame_rate_hz: range(1e6),
                pulse_width_us: range(1e6),
            },
            trigger: TriggerRouting {
                area_trigger_mode: Ok("Generator".into()),
                link_trigger_source: Ok("0".into()),
                trigger_state: Ok("Stopped".into()),
                pulse_width_us: Ok(100.0),
            },
        }),
    };
    Inventory {
        board: BoardFacts {
            serial: "board-7".into(),
            model: BOARD_MODELS[0].into(),
            applet: Hardware::APPLET.into(),
            sdk_version: "0".into(),
        },
        front_reference_high: Ok(true),
        connection: Some(BoardConnection {
            current: link,
            highest: Some(link),
        }),
        cameras: vec![camera("left", 0), camera("right", 1)],
    }
}

fn comparison(settings: &Settings, found: &Inventory, name: &str) -> Comparison {
    compare(settings, found)
        .comparisons
        .into_iter()
        .find(|item| item.name == name)
        .unwrap()
}

#[test]
fn the_acknowledgement_has_to_use_the_only_board() {
    let mut settings = session();
    let index = "recording.acknowledgement_board_index";
    settings.recording.acknowledgement_board_index = 1;
    let wrong = comparison(&settings, &inventory(), index);
    assert!(!wrong.passed);
    assert_eq!(wrong.actual, 0);
    assert!(
        wrong
            .note
            .unwrap()
            .contains("acknowledgement_board_index = 0")
    );
    settings.recording.acknowledgement_board_index = 0;
    assert!(comparison(&settings, &inventory(), index).passed);
}

#[test]
fn a_reduced_readout_limit_is_reported_without_assuming_the_unbinned_sensor_size() {
    use cam_recorder_events::{ColorChoice, Style};

    let mut found = inventory();
    let state = found.cameras[0].state.as_mut().unwrap();
    state.settings.width = Ok(1224);
    state.settings.height = Ok(1024);
    state.ranges.width.as_mut().unwrap().highest = 1224.0;
    state.ranges.height.as_mut().unwrap().highest = 1024.0;
    let settings = session();
    for (name, maximum, pixels) in [
        ("camera1.roi_x_bounds", "WidthMax", 1224.0),
        ("camera1.roi_y_bounds", "HeightMax", 1024.0),
    ] {
        let bounds = comparison(&settings, &found, name);
        assert!(!bounds.passed);
        assert_eq!(bounds.actual["maximum"], pixels);
        let note = bounds.note.unwrap();
        assert!(note.contains(maximum) && note.contains("binning"), "{note}");
    }
    assert!(comparison(&settings, &found, "camera2.roi_x_bounds").passed);
    let list = crate::inventory::Inventory::from(found);
    let style = Style::for_stream(ColorChoice::Never, &std::io::stdout());
    let text = list.text(true, false, style);
    assert!(
        text.contains("1224 × 1024 pixels with the current binning"),
        "{text}"
    );
}

#[test]
fn the_rounded_pulse_must_leave_a_pause_before_the_next_frame() {
    let mut settings = session();
    let pulse = "camera1.pulse_width_us";
    settings.hardware.pulse_width_us = 4999.999;
    let long = comparison(&settings, &inventory(), pulse);
    assert!(!long.passed);
    assert!(long.note.unwrap().contains("5000 us"));
    settings.hardware.pulse_width_us = 4999.9968;
    assert!(comparison(&settings, &inventory(), pulse).passed);
}

#[test]
fn another_exposure_still_needs_time_before_the_next_frame() {
    let mut settings = session();
    settings.hardware.frame_rate_hz = 210.0;
    for (exposure, fits) in [(4475.0, true), (4476.0, false), (4760.0, false)] {
        for camera in settings.cameras.values_mut() {
            camera.settings.exposure_time_us = exposure;
        }
        let rate = comparison(&settings, &inventory(), "camera1.data_rate_hz");
        assert!(rate.estimated);
        assert_eq!(rate.passed, fits, "{rate:?}");
    }
}

#[test]
fn the_readout_limits_the_rate_even_with_other_settings() {
    let mut settings = session();
    let mut found = inventory();
    let state = found.cameras[0].state.as_mut().unwrap();
    state.settings.exposure_time_us = Ok(900.0);
    settings.hardware.frame_rate_hz = 213.0;
    let rate = comparison(&settings, &found, "camera1.data_rate_hz");
    assert!(rate.estimated && !rate.passed, "{rate:?}");
    assert_eq!(rate.actual["maximum"], 212.61);

    for camera in settings.cameras.values_mut() {
        camera.settings.readout_region =
            cam_recorder_model::ReadoutRegion::new(0, 0, 2448, 1024).unwrap();
    }
    // With 1024 lines the measured limit was 383 Hz before the margin.
    for (hz, fits) in [(381.0, true), (382.0, false)] {
        settings.hardware.frame_rate_hz = hz;
        let rate = comparison(&settings, &found, "camera1.data_rate_hz");
        assert_eq!(rate.passed, fits, "{rate:?}");
    }
}

#[test]
fn only_measured_limits_refuse_a_session_that_the_cameras_are_not_set_to() {
    use PixelFormat::{Mono8, Mono12};
    let mut settings = session();
    let mut found = inventory();
    let state = found.cameras[0].state.as_mut().unwrap();
    state.settings.width = Ok(640);
    for (format, width, height, hz, fits, is_doubtful) in [
        // The estimate is 0.2 us too long for this rate.
        (Mono8, 2448, 1984, 218.68, true, true),
        (Mono8, 2448, 1983, 218.68, true, false),
        (Mono8, 2448, 1984, 250.0, true, true),
        (Mono8, 1224, 2048, 213.0, true, true),
        (Mono8, 2448, 2048, 213.0, false, false),
        (Mono12, 2448, 2048, 144.7, true, false),
        (Mono12, 2448, 2048, 146.0, false, false),
        (Mono12, 2048, 1536, 218.6, true, false),
        (Mono12, 2048, 1536, 219.0, false, false),
    ] {
        settings.pixel_format = format;
        settings.hardware.frame_rate_hz = hz;
        for camera in settings.cameras.values_mut() {
            camera.settings.exposure_time_us = 1000.0;
            camera.settings.readout_region =
                cam_recorder_model::ReadoutRegion::new(0, 0, width, height).unwrap();
        }
        let rate = comparison(&settings, &found, "camera1.data_rate_hz");
        assert!(rate.estimated);
        assert_eq!(
            rate.passed, fits,
            "{format} {width}x{height} {hz} Hz: {rate:?}"
        );
        let note = rate.note.unwrap();
        assert_eq!(note.contains("may refuse"), is_doubtful, "{hz} Hz: {note}");
    }
}

#[test]
fn the_black_level_range_follows_the_requested_pixel_format() {
    let mut settings = session();
    let mut found = inventory();
    let state = found.cameras[1].state.as_mut().unwrap();
    state.settings.pixel_format = Ok("Mono12".into());
    state.ranges.black_level.as_mut().unwrap().highest = 4095.0;
    for (format, maximum) in [(PixelFormat::Mono8, 1023.75), (PixelFormat::Mono12, 4095.0)] {
        settings.pixel_format = format;
        for (level, fits) in [(maximum, true), (maximum + 0.0625, false), (1.03, false)] {
            for camera in settings.cameras.values_mut() {
                camera.settings.black_level = level;
            }
            for name in ["camera1.black_level", "camera2.black_level"] {
                let check = comparison(&settings, &found, name);
                assert_eq!(check.passed, fits, "{format} {check:?}");
                assert_eq!(check.actual["maximum"], maximum, "{format} {check:?}");
            }
        }
    }
}
#[test]
fn an_unknown_pcie_connection_only_warns_but_an_insufficient_one_fails() {
    let settings = session();
    let mut found = inventory();
    let name = "hardware.data_rate_hz";
    let mut connection = found.connection.take().unwrap();
    let unknown = comparison(&settings, &found, name);
    assert!(unknown.passed && unknown.actual.is_null());
    let note = unknown.note.unwrap();
    assert!(
        note.contains("PCIe") && note.contains("slot speed") && note.contains("lane count"),
        "{note}"
    );
    connection.highest = None;
    found.connection = Some(connection);
    let partial = comparison(&settings, &found, name);
    assert!(partial.passed && partial.actual["maximum"].is_number());
    assert!(
        partial
            .note
            .unwrap()
            .contains("maximum link speed or lane count is unknown")
    );
    connection.current.lanes = 1;
    found.connection = Some(connection);
    let insufficient = comparison(&settings, &found, name);
    assert!(!insufficient.passed);
    assert!(insufficient.note.unwrap().contains("at most 815 MB/s"));
}

#[test]
fn a_slow_camera_connection_warns_even_when_the_rate_fits() {
    let settings = session();
    let mut found = inventory();
    found.cameras[0].link = Ok("CXP6_X1".into());
    let checks = compare(&settings, &found).comparisons;
    assert!(checks.iter().all(|check| check.passed));
    let notes: Vec<_> = checks
        .iter()
        .filter_map(|check| check.note.as_deref())
        .collect();
    assert_eq!(notes.len(), 1);
    for part in ["camera1", "CXP6_X1", "CXP-12", "cable"] {
        assert!(notes[0].contains(part), "{notes:?}");
    }
}

#[test]
fn a_low_reported_rate_explains_only_a_possible_camera_limit() {
    let settings = session();
    let mut found = inventory();
    let name = "camera1.data_rate_hz";
    let state = found.cameras[0].state.as_mut().unwrap();
    state.settings.acquisition_frame_rate_enable = Ok(true);
    let rate = comparison(&settings, &found, name);
    assert!(rate.passed && !rate.estimated, "{rate:?}");
    assert!(rate.note.unwrap().contains("switches it off"));

    let state = found.cameras[0].state.as_mut().unwrap();
    let limits = state.limits.as_mut().unwrap();
    limits.sensor_hz = 100.0;
    limits.link_hz = 100.0;
    for switch in [
        Ok(false),
        Err(CameraError::Failed("unknown".into())),
        Ok(true),
    ] {
        let state = found.cameras[0].state.as_mut().unwrap();
        state.settings.acquisition_frame_rate_enable = switch.clone();
        let rate = comparison(&settings, &found, name);
        assert!(!rate.passed && !rate.estimated, "{rate:?}");
        assert_eq!(rate.actual["maximum"], 99.5);
        let note = rate.note.unwrap();
        match switch {
            Ok(false) => assert!(!note.contains("AcquisitionFrameRateEnable"), "{note}"),
            Ok(true) => {
                assert!(note.contains("AcquisitionFrameRateEnable is on"), "{note}");
                assert!(note.contains("run `check` again"), "{note}");
                assert!(!note.contains("cannot deliver"), "{note}");
            }
            Err(_) => assert!(
                note.contains("Could not read AcquisitionFrameRateEnable"),
                "{note}"
            ),
        }
    }

    // An unusable reading is a different failure.
    let state = found.cameras[0].state.as_mut().unwrap();
    state.limits.as_mut().unwrap().sensor_hz = 0.0;
    let rate = comparison(&settings, &found, name);
    assert!(!rate.passed, "{rate:?}");
    let note = rate.note.unwrap();
    assert!(note.contains("unusable"), "{note}");
    assert!(!note.contains("AcquisitionFrameRateEnable"), "{note}");
}

#[test]
fn the_highest_rate_shown_is_never_below_a_rate_that_passed() {
    let mut settings = session();
    let found = inventory();
    for (hz, fits) in [(212.611, true), (212.612, false)] {
        settings.hardware.frame_rate_hz = hz;
        let rate = comparison(&settings, &found, "camera1.data_rate_hz");
        assert_eq!(rate.passed, fits);
        let maximum = rate.actual["maximum"].as_f64().unwrap();
        assert_eq!(maximum >= hz, fits, "{rate:?}");
    }
}
